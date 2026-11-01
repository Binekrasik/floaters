//! Raw Wayland transactions exercise callback selection without a GPU or client toolkit.
use super::*;
use smithay::{
    backend::renderer::element::{
        RenderElementPresentationState, RenderElementState, RenderElementStates,
    },
    reexports::{calloop::EventLoop, wayland_server::Display},
};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
};

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_ne_bytes()).collect()
}
fn drain(stream: &mut UnixStream) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(len) => bytes.extend_from_slice(&buffer[..len]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    Ok(bytes)
}
#[test]
fn cursor_root_callbacks_follow_actual_surface_visibility_and_nested_has_no_presentation_global()
-> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (server, mut wire) = UnixStream::pair()?;
    wire.set_nonblocking(true)?;
    let client = display.handle().insert_client(server, client_data())?;
    wire.write_all(&words(&[1, (12 << 16) | 1, 2]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let globals = drain(&mut wire)?;
    let mut remaining = globals.as_slice();
    let mut compositor = None;
    while remaining.len() >= 8 {
        let size = usize::try_from(u32::from_ne_bytes(remaining[4..8].try_into()?) >> 16)?;
        let event = &remaining[..size];
        let length = usize::try_from(u32::from_ne_bytes(event[12..16].try_into()?))?;
        let name = &event[16..16 + length - 1];
        assert_ne!(name, b"wp_presentation");
        if name == b"wl_compositor" {
            compositor = Some(u32::from_ne_bytes(event[8..12].try_into()?));
        }
        remaining = &remaining[size..];
    }
    let mut bind = words(&[2, 40 << 16, compositor.expect("compositor global"), 14]);
    bind.extend_from_slice(b"wl_compositor\0\0\0");
    bind.extend_from_slice(&words(&[5, 3]));
    // The interface string contains thirteen letters and a terminating NUL, padded to sixteen bytes.
    wire.write_all(&bind)?;
    wire.write_all(&words(&[
        3,
        12 << 16,
        4,
        4,
        (12 << 16) | 3,
        5,
        4,
        (8 << 16) | 6,
    ]))?;
    display.dispatch_clients(&mut state)?;
    let surface = client.object_from_protocol_id::<WlSurface>(&display.handle(), 4)?;
    compositor::give_role(&surface, "cursor_image").unwrap();
    state.cursor = CursorImageStatus::Surface(surface.clone());
    let output = smithay::output::Output::new(
        "test".into(),
        smithay::output::PhysicalProperties {
            size: (0, 0).into(),
            subpixel: smithay::output::Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
        },
    );
    let mut states = RenderElementStates::default();
    crate::scene::update_surface_outputs(std::slice::from_ref(&surface), &output, &states);
    smithay::desktop::utils::send_frames_surface_tree(
        &surface,
        &output,
        Duration::from_millis(1),
        None,
        smithay::desktop::utils::surface_primary_scanout_output,
    );
    let pending = || {
        compositor::with_states(&surface, |data| {
            data.cached_state
                .get::<SurfaceAttributes>()
                .current()
                .frame_callbacks
                .len()
        })
    };
    assert_eq!(pending(), 1);
    states.states.insert(
        (&surface).into(),
        RenderElementState {
            visible_area: 64,
            presentation_state: RenderElementPresentationState::ZeroCopy,
        },
    );
    crate::scene::update_surface_outputs(std::slice::from_ref(&surface), &output, &states);
    smithay::desktop::utils::send_frames_surface_tree(
        &surface,
        &output,
        Duration::from_millis(2),
        None,
        smithay::desktop::utils::surface_primary_scanout_output,
    );
    assert_eq!(pending(), 0);
    assert!(smithay::desktop::utils::surface_presentation_feedback_flags_from_states(&surface, &states).contains(smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::ZeroCopy));
    display.flush_clients()?;
    let callbacks = drain(&mut wire)?;
    assert!(
        callbacks
            .windows(12)
            .any(|event| event == words(&[5, 12 << 16, 2]))
    );
    Ok(())
}
