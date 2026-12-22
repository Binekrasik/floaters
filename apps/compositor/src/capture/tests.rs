use crate::capture::{session::SessionLifecycle, shm::validate_shm_buffer};
use smithay::{reexports::wayland_server::protocol::wl_shm, wayland::shm::BufferData};

#[test]
fn shm_buffer_validation_rejects_overflows_and_mismatches() {
    let valid = BufferData {
        offset: 0,
        width: 100,
        height: 50,
        stride: 400,
        format: wl_shm::Format::Argb8888,
    };
    assert!(validate_shm_buffer(valid, 100 * 50 * 4, (100, 50)));
    assert!(validate_shm_buffer(
        BufferData {
            format: wl_shm::Format::Xbgr8888,
            stride: 512,
            offset: 64,
            ..valid
        },
        64 + 49 * 512 + 400,
        (100, 50),
    ));
    // Pool too small by one byte.
    assert!(!validate_shm_buffer(valid, 100 * 50 * 4 - 1, (100, 50)));
    // Dimension mismatch.
    assert!(!validate_shm_buffer(valid, 100 * 50 * 4, (101, 50)));
    // Stride too narrow.
    assert!(!validate_shm_buffer(
        BufferData {
            stride: 396,
            ..valid
        },
        100 * 50 * 4,
        (100, 50),
    ));
    // Negative offset / unsupported format.
    assert!(!validate_shm_buffer(
        BufferData {
            offset: -4,
            ..valid
        },
        100 * 50 * 4,
        (100, 50),
    ));
    assert!(!validate_shm_buffer(
        BufferData {
            format: wl_shm::Format::Rgb565,
            ..valid
        },
        100 * 50 * 4,
        (100, 50),
    ));
}

#[test]
fn session_lifecycle_tracks_first_frame_and_dirty_state() {
    let mut lifecycle = SessionLifecycle::Active {
        first_frame_sent: false,
        dirty: false,
    };
    assert!(lifecycle.is_ready(), "first frame captures even when clean");
    lifecycle.mark_captured();
    assert!(!lifecycle.is_ready(), "subsequent frame waits for damage");
    // Also while the started capture is still in flight.
    lifecycle.mark_dirty();
    assert!(lifecycle.is_ready(), "damage wakes the next capture");
    lifecycle = SessionLifecycle::Stopped;
    assert!(lifecycle.is_stopped());
    assert!(!lifecycle.is_ready());
}
