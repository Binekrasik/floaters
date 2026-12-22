//! Requests of the ext capture protocols.
use super::{
    MAX_SESSIONS,
    constraints::{MAX_DAMAGE_RECTS, send_constraints},
    handles::{
        CaptureTarget, CursorSessionData, CursorSessionId, FrameData, FrameHandle, ManagerData,
        Outcome, SessionData, SessionHandle, SessionId, SourceData,
    },
    session::{CaptureSession, CaptureState, CursorSession, PendingFrame, stop_session},
};
use crate::state::State;
use floaters_core::WindowId;
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::ext::{
            image_capture_source::v1::server::{
                ext_foreign_toplevel_image_capture_source_manager_v1,
                ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
                ext_image_capture_source_v1, ext_image_capture_source_v1::ExtImageCaptureSourceV1,
                ext_output_image_capture_source_manager_v1,
                ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
            },
            image_copy_capture::v1::server::{
                ext_image_copy_capture_cursor_session_v1,
                ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
                ext_image_copy_capture_frame_v1,
                ext_image_copy_capture_frame_v1::{ExtImageCopyCaptureFrameV1, FailureReason},
                ext_image_copy_capture_manager_v1,
                ext_image_copy_capture_manager_v1::{
                    ExtImageCopyCaptureManagerV1, Options as CaptureOptions,
                },
                ext_image_copy_capture_session_v1,
                ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
            },
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::ClientId,
        },
    },
    utils::Rectangle,
    wayland::foreign_toplevel_list::ForeignToplevelHandle,
};
use std::time::Duration;

// --- Wayland protocol dispatch implementations ---

impl GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtOutputImageCaptureSourceManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &ExtOutputImageCaptureSourceManagerV1,
        request: ext_output_image_capture_source_manager_v1::Request,
        _data: &ManagerData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_output_image_capture_source_manager_v1::Request::CreateSource {
            source,
            output,
        } = request
        {
            let target = Output::from_resource(&output)
                .and_then(|output| state.output_id_for_output(&output))
                .map_or(CaptureTarget::Dead, CaptureTarget::Output);
            data_init.init(source, SourceData(target));
        }
    }
}

impl GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtForeignToplevelImageCaptureSourceManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &ExtForeignToplevelImageCaptureSourceManagerV1,
        request: ext_foreign_toplevel_image_capture_source_manager_v1::Request,
        _data: &ManagerData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_foreign_toplevel_image_capture_source_manager_v1::Request::CreateSource {
            source,
            toplevel_handle,
        } = request
        {
            let target = ForeignToplevelHandle::from_resource(&toplevel_handle)
                .filter(|handle| !handle.is_closed())
                .and_then(|handle| handle.user_data().get::<WindowId>().copied())
                .filter(|id| state.windows.contains_key(id))
                .map_or(CaptureTarget::Dead, CaptureTarget::Toplevel);
            data_init.init(source, SourceData(target));
        }
    }
}

impl Dispatch<ExtImageCaptureSourceV1, SourceData> for State {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ExtImageCaptureSourceV1,
        _request: ext_image_capture_source_v1::Request,
        _data: &SourceData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl GlobalDispatch<ExtImageCopyCaptureManagerV1, ManagerData> for State {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ExtImageCopyCaptureManagerV1>,
        _global_data: &ManagerData,
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ManagerData);
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ManagerData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        manager: &ExtImageCopyCaptureManagerV1,
        request: ext_image_copy_capture_manager_v1::Request,
        _data: &ManagerData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_image_copy_capture_manager_v1::Request::CreateSession {
                session,
                source,
                options,
            } => {
                let paint_cursors = match options {
                    WEnum::Value(opts)
                        if (opts.bits() & !CaptureOptions::PaintCursors.bits()) == 0 =>
                    {
                        opts.contains(CaptureOptions::PaintCursors)
                    }
                    _ => {
                        data_init.init(session, SessionData(SessionId(0)));
                        manager.post_error(
                            ext_image_copy_capture_manager_v1::Error::InvalidOption,
                            "invalid capture session option bits",
                        );
                        return;
                    }
                };
                let target = source
                    .data::<SourceData>()
                    .map_or(CaptureTarget::Dead, |data| data.0);
                let target_size = state.capture_target_size(target);
                if state.capture.sessions.len() >= MAX_SESSIONS || target_size.is_none() {
                    let resource = data_init.init(session, SessionData(SessionId(0)));
                    resource.stopped();
                    return;
                }
                let size = target_size.expect("checked Some");
                let id = SessionId(state.capture.alloc_id());
                let resource = data_init.init(session, SessionData(id));
                state.ensure_dmabuf_constraints();
                send_constraints(&resource, size, state.capture.cached_constraints.as_ref());
                let min_interval = state.capture_min_interval(target);
                state.capture.sessions.insert(
                    id,
                    CaptureSession::new(
                        SessionHandle::Ext(resource),
                        target,
                        paint_cursors,
                        size,
                        min_interval,
                    ),
                );
            }
            ext_image_copy_capture_manager_v1::Request::CreatePointerCursorSession {
                session,
                source,
                pointer: _,
            } => {
                let target = source
                    .data::<SourceData>()
                    .map_or(CaptureTarget::Dead, |data| data.0);
                let alive = state.capture_target_size(target).is_some();
                if state.capture.cursor_sessions.len() >= MAX_SESSIONS || !alive {
                    data_init.init(session, CursorSessionData(CursorSessionId(0)));
                    return;
                }
                let id = CursorSessionId(state.capture.alloc_id());
                let resource = data_init.init(session, CursorSessionData(id));
                state.capture.cursor_sessions.insert(
                    id,
                    CursorSession {
                        resource,
                        target,
                        capture_session: None,
                        stopped: false,
                        entered: false,
                        position: None,
                        hotspot: None,
                    },
                );
                let now = Duration::from_micros(state.clock.now().as_micros());
                state.flush_capture_cursor_meta(now, true);
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, CursorSessionData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        cursor_resource: &ExtImageCopyCaptureCursorSessionV1,
        request: ext_image_copy_capture_cursor_session_v1::Request,
        data: &CursorSessionData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_image_copy_capture_cursor_session_v1::Request::GetCaptureSession { session } =
            request
        {
            let Some(cursor) = state.capture.cursor_sessions.get(&data.0) else {
                let resource = data_init.init(session, SessionData(SessionId(0)));
                resource.stopped();
                return;
            };
            if cursor.capture_session.is_some() {
                data_init.init(session, SessionData(SessionId(0)));
                cursor_resource.post_error(
                    ext_image_copy_capture_cursor_session_v1::Error::DuplicateSession,
                    "get_capture_session already called on this cursor session",
                );
                return;
            }
            if cursor.stopped || state.capture.sessions.len() >= MAX_SESSIONS {
                let resource = data_init.init(session, SessionData(SessionId(0)));
                resource.stopped();
                return;
            }
            let size = state.current_cursor_size_and_hotspot().0;
            let session_id = SessionId(state.capture.alloc_id());
            let resource = data_init.init(session, SessionData(session_id));
            state.ensure_dmabuf_constraints();
            send_constraints(&resource, size, state.capture.cached_constraints.as_ref());
            if let Some(cursor) = state.capture.cursor_sessions.get_mut(&data.0) {
                cursor.capture_session = Some(session_id);
            }
            state.capture.sessions.insert(
                session_id,
                CaptureSession::new(
                    SessionHandle::Ext(resource),
                    CaptureTarget::Cursor(data.0),
                    false,
                    size,
                    Duration::ZERO,
                ),
            );
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ExtImageCopyCaptureCursorSessionV1,
        data: &CursorSessionData,
    ) {
        if let Some(cursor) = state.capture.cursor_sessions.remove(&data.0)
            && let Some(session_id) = cursor.capture_session
            && let Some(session) = state.capture.sessions.get_mut(&session_id)
        {
            stop_session(session, &mut state.capture.retired_guards);
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, SessionData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        session_resource: &ExtImageCopyCaptureSessionV1,
        request: ext_image_copy_capture_session_v1::Request,
        data: &SessionData,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let ext_image_copy_capture_session_v1::Request::CreateFrame { frame } = request {
            let Some(session) = state.capture.sessions.get(&data.0) else {
                // Inert / already-stopped session: create an inert frame that will fail on capture.
                data_init.init(
                    frame,
                    FrameData {
                        session: SessionId(0),
                        frame_id: 0,
                    },
                );
                return;
            };
            if session.frame.is_some() {
                data_init.init(
                    frame,
                    FrameData {
                        session: SessionId(0),
                        frame_id: 0,
                    },
                );
                session_resource.post_error(
                    ext_image_copy_capture_session_v1::Error::DuplicateFrame,
                    "previous frame object must be destroyed before creating another",
                );
                return;
            }
            let frame_id = state.capture.alloc_id();
            let resource = data_init.init(
                frame,
                FrameData {
                    session: data.0,
                    frame_id,
                },
            );
            if let Some(session) = state.capture.sessions.get_mut(&data.0) {
                session.frame = Some(PendingFrame {
                    id: frame_id,
                    resource: FrameHandle::Ext(resource),
                    buffer: None,
                    damage: Vec::new(),
                    captured: false,
                    outcome: Outcome::Pending,
                    submitted: false,
                });
            }
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ExtImageCopyCaptureSessionV1,
        data: &SessionData,
    ) {
        if let Some(mut session) = state.capture.sessions.remove(&data.0) {
            if let Some(in_flight) = session.in_flight.take() {
                CaptureState::retire_in_flight(&mut state.capture.retired_guards, in_flight);
            }
            if let Some(frame) = &mut session.frame
                && frame.captured
                && !frame.is_done()
            {
                frame.fail(FailureReason::Stopped);
            }
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, FrameData> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        frame_resource: &ExtImageCopyCaptureFrameV1,
        request: ext_image_copy_capture_frame_v1::Request,
        data: &FrameData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        if matches!(request, ext_image_copy_capture_frame_v1::Request::Destroy) {
            return;
        }
        let Some(session) = state.capture.sessions.get_mut(&data.session) else {
            if matches!(request, ext_image_copy_capture_frame_v1::Request::Capture) {
                frame_resource.failed(FailureReason::Stopped);
            }
            return;
        };
        let Some(frame) = session
            .frame
            .as_mut()
            .filter(|frame| frame.id == data.frame_id)
        else {
            return;
        };
        match request {
            ext_image_copy_capture_frame_v1::Request::AttachBuffer { buffer } => {
                if frame.captured {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "cannot attach buffer after capture",
                    );
                    return;
                }
                frame.buffer = Some(buffer);
            }
            ext_image_copy_capture_frame_v1::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                if frame.captured {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "cannot damage buffer after capture",
                    );
                    return;
                }
                if x < 0 || y < 0 || width <= 0 || height <= 0 {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::InvalidBufferDamage,
                        "damage coordinates must be non-negative with positive size",
                    );
                    return;
                }
                if frame.damage.len() < MAX_DAMAGE_RECTS {
                    frame
                        .damage
                        .push(Rectangle::new((x, y).into(), (width, height).into()));
                }
            }
            ext_image_copy_capture_frame_v1::Request::Capture => {
                if frame.captured {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::AlreadyCaptured,
                        "capture already sent for this frame",
                    );
                    return;
                }
                if frame.buffer.is_none() {
                    frame_resource.post_error(
                        ext_image_copy_capture_frame_v1::Error::NoBuffer,
                        "capture sent without attach_buffer",
                    );
                    return;
                }
                frame.captured = true;
                if session.lifecycle.is_stopped() {
                    frame.fail(FailureReason::Stopped);
                    return;
                }
                let buffer = frame.buffer.clone().expect("checked Some");
                let size = session.buffer_size;
                let ready_now = session.lifecycle.is_ready();
                if state
                    .buffer_matches_constraints(data.session, &buffer, size)
                    .is_err()
                {
                    if let Some(session) = state.capture.sessions.get_mut(&data.session)
                        && let Some(frame) = &mut session.frame
                        && frame.id == data.frame_id
                    {
                        frame.fail(FailureReason::BufferConstraints);
                    }
                    return;
                }
                if ready_now {
                    // Wake nested backend immediately; DRM and headless check `has_ready_work`.
                    if let Some(nested) = &mut state.nested {
                        nested.window.request_redraw();
                    }
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &ExtImageCopyCaptureFrameV1,
        data: &FrameData,
    ) {
        if let Some(session) = state.capture.sessions.get_mut(&data.session)
            && session
                .frame
                .as_ref()
                .is_some_and(|frame| frame.id == data.frame_id)
        {
            session.frame = None;
        }
    }
}
