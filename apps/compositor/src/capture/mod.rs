//! `ext-image-capture-source-v1` and `ext-image-copy-capture-v1`: display, toplevel and cursor
//! capture into client-submitted `wl_shm` or `zwp_linux_dmabuf_v1` buffers. [`wlr`] offers display
//! capture through `wlr-screencopy-unstable-v1` as well, on the same sessions and render path.
//!
//! Ownership and threading: owned by [`State`] on the single calloop thread. Sessions and cursor
//! sessions are stored in maps keyed by monotonic IDs and capped at [`MAX_SESSIONS`].
//!
//! Security: while secure mode is active, output captures draw the blurred desktop snapshot (or
//! clear color) without the prompt surface so passwords are never leaked into a stream.
mod constraints;
mod elements;
mod handles;
mod protocol;
mod service;
mod session;
mod shm;
#[cfg(test)]
mod tests;
mod wlr;

use crate::state::State;
pub(crate) use handles::ManagerData;
pub(crate) use session::CaptureState;
use smithay::reexports::{
    wayland_protocols::ext::{
        image_capture_source::v1::server::{
            ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::server::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
    },
    wayland_server::DisplayHandle,
};

const VERSION: u32 = 1;
/// Upper bound on concurrent capture sessions to keep untrusted clients bounded.
const MAX_SESSIONS: usize = 64;

/// Registers the image capture source and copy-capture Wayland globals.
pub(crate) fn init(display: &DisplayHandle) {
    display.create_global::<State, ExtOutputImageCaptureSourceManagerV1, _>(VERSION, ManagerData);
    display.create_global::<State, ExtForeignToplevelImageCaptureSourceManagerV1, _>(
        VERSION,
        ManagerData,
    );
    display.create_global::<State, ExtImageCopyCaptureManagerV1, _>(VERSION, ManagerData);
    wlr::init(display);
}
