//! Protocol objects of a session and its frames, for either capture protocol.
use super::wlr;
use floaters_core::{OutputId, WindowId};
use smithay::reexports::{
    wayland_protocols::ext::image_copy_capture::v1::server::{
        ext_image_copy_capture_frame_v1::{ExtImageCopyCaptureFrameV1, FailureReason},
        ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    },
    wayland_server::{Resource, protocol::wl_output},
};
use std::time::Duration;

/// Global and manager user data.
pub(crate) struct ManagerData;

/// What an `ExtImageCaptureSourceV1` refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureTarget {
    Output(OutputId),
    Toplevel(WindowId),
    Cursor(CursorSessionId),
    Dead,
}

/// User data on `ExtImageCaptureSourceV1`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SourceData(pub(crate) CaptureTarget);

/// Monotonic capture session identifier. `SessionId(0)` is reserved for inert error resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SessionId(pub(super) u64);

/// Monotonic pointer cursor session identifier. `CursorSessionId(0)` is inert.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CursorSessionId(pub(super) u64);

/// User data on [`ExtImageCopyCaptureSessionV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct SessionData(pub(super) SessionId);

/// User data on [`ExtImageCopyCaptureFrameV1`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameData {
    pub(super) session: SessionId,
    pub(super) frame_id: u64,
}

/// User data on `ExtImageCopyCaptureCursorSessionV1`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CursorSessionData(pub(super) CursorSessionId);

/// The protocol object a [`CaptureSession`](crate::capture::session::CaptureSession) answers through.
pub(super) enum SessionHandle {
    Ext(ExtImageCopyCaptureSessionV1),
    /// wlr-screencopy has no session object; each of its copies is a session with one frame.
    Wlr(wlr::StreamKey),
}

impl SessionHandle {
    pub(super) fn is_alive(&self) -> bool {
        match self {
            Self::Ext(session) => session.is_alive(),
            Self::Wlr(_) => true,
        }
    }

    pub(super) fn stopped(&self) {
        match self {
            Self::Ext(session) => session.stopped(),
            Self::Wlr(_) => {}
        }
    }
}

/// The protocol object a [`PendingFrame`](crate::capture::session::PendingFrame) answers through.
pub(super) enum FrameHandle {
    Ext(ExtImageCopyCaptureFrameV1),
    Wlr(wlr::Frame),
}

impl FrameHandle {
    pub(super) fn is_alive(&self) -> bool {
        match self {
            Self::Ext(frame) => frame.is_alive(),
            Self::Wlr(frame) => frame.is_alive(),
        }
    }

    pub(super) fn failed(&self, reason: FailureReason) {
        match self {
            Self::Ext(frame) => frame.failed(reason),
            Self::Wlr(frame) => frame.failed(),
        }
    }

    /// Reports a finished copy of `size` pixels, all of them damaged.
    pub(super) fn ready(&self, now: Duration, size: (u32, u32)) {
        let secs = now.as_secs();
        let sec_hi = u32::try_from(secs >> 32).unwrap_or(0);
        let sec_lo = u32::try_from(secs & 0xffff_ffff).unwrap_or(0);
        let nsec = now.subsec_nanos();
        match self {
            Self::Ext(frame) => {
                frame.transform(wl_output::Transform::Normal);
                frame.damage(
                    0,
                    0,
                    i32::try_from(size.0).unwrap_or(i32::MAX),
                    i32::try_from(size.1).unwrap_or(i32::MAX),
                );
                frame.presentation_time(sec_hi, sec_lo, nsec);
                frame.ready();
            }
            Self::Wlr(frame) => frame.ready((sec_hi, sec_lo, nsec), size),
        }
    }
}

/// What became of a frame a client asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Pending,
    Delivered,
    Failed,
}
