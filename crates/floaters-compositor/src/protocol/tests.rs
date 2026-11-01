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
fn client_surface(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<(UnixStream, WlSurface)> {
    let (server, mut wire) = UnixStream::pair()?;
    wire.set_nonblocking(true)?;
    let client = display.handle().insert_client(server, client_data())?;
    wire.write_all(&words(&[1, (12 << 16) | 1, 2]))?;
    display.dispatch_clients(state)?;
    display.flush_clients()?;
    let globals = drain(&mut wire)?;
    let mut remaining = globals.as_slice();
    let mut compositor = None;
    let mut cursor_shape = false;
    while remaining.len() >= 8 {
        let size = usize::try_from(u32::from_ne_bytes(remaining[4..8].try_into()?) >> 16)?;
        let event = &remaining[..size];
        let length = usize::try_from(u32::from_ne_bytes(event[12..16].try_into()?))?;
        let name = &event[16..16 + length - 1];
        assert_ne!(name, b"wp_presentation");
        if name == b"wl_compositor" {
            compositor = Some(u32::from_ne_bytes(event[8..12].try_into()?));
        }
        cursor_shape |= name == b"wp_cursor_shape_manager_v1";
        remaining = &remaining[size..];
    }
    assert!(cursor_shape, "named cursor protocol must be advertised");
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
    display.dispatch_clients(state)?;
    let surface = client.object_from_protocol_id::<WlSurface>(&display.handle(), 4)?;
    Ok((wire, surface))
}

#[test]
fn unfinished_client_commit_keeps_its_current_state_and_other_clients_progress()
-> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut busy_wire, busy) = client_surface(&mut display, &mut state)?;
    let (mut ready_wire, ready) = client_surface(&mut display, &mut state)?;
    let fence = compositor::Barrier::new(false);
    compositor::add_blocker(&busy, fence.clone());
    let commit = words(&[4, (12 << 16) | 8, 2, 4, (12 << 16) | 3, 6, 4, (8 << 16) | 6]);
    busy_wire.write_all(&commit)?;
    ready_wire.write_all(&commit)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    let committed = |surface| {
        compositor::with_states(surface, |states| {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            let attributes = attributes.current();
            (attributes.buffer_scale, attributes.frame_callbacks.len())
        })
    };
    assert_eq!(
        committed(&busy),
        (1, 1),
        "retain the application's ready state"
    );
    assert_eq!(
        committed(&ready),
        (2, 2),
        "another client must still commit"
    );
    assert!(!fence.is_signaled());

    fence.signal();
    let client = busy.client().expect("test client is connected");
    state
        .client_compositor_state(&client)
        .blocker_cleared(&mut state, &display.handle());
    assert_eq!(
        committed(&busy),
        (2, 2),
        "apply the waiting commit once it is ready"
    );
    Ok(())
}

#[test]
fn pointer_surface_callbacks_follow_visibility_and_nested_has_no_presentation_global()
-> anyhow::Result<()> {
    for role in [
        smithay::wayland::seat::CURSOR_IMAGE_ROLE,
        smithay::wayland::selection::data_device::DND_ICON_ROLE,
    ] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface) = client_surface(&mut display, &mut state)?;
        compositor::give_role(&surface, role).unwrap();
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
        let other = smithay::output::Output::new("other".into(), output.physical_properties());
        states
            .states
            .get_mut(&(&surface).into())
            .unwrap()
            .visible_area = 32;
        crate::scene::update_surface_outputs(std::slice::from_ref(&surface), &other, &states);
        assert_eq!(
            compositor::with_states(&surface, |states| {
                smithay::desktop::utils::surface_primary_scanout_output(&surface, states)
            }),
            Some(output)
        );
    }
    Ok(())
}

#[test]
fn drag_icon_offsets_commit_once_and_drop_or_destruction_clears_the_icon() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = client_surface(&mut display, &mut state)?;
    compositor::give_role(
        &surface,
        smithay::wayland::selection::data_device::DND_ICON_ROLE,
    )
    .unwrap();
    let seat = state.seat.clone();
    ClientDndGrabHandler::started(&mut state, None, Some(surface.clone()), seat.clone());
    wire.write_all(&words(&[
        4,
        (16 << 16) | 0x000a,
        (-12i32).cast_unsigned(),
        (-18i32).cast_unsigned(),
        4,
        (8 << 16) | 6,
    ]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.drag_icon.as_ref().unwrap().offset, (-12, -18).into());
    assert_eq!(
        state
            .drag_icon
            .as_ref()
            .unwrap()
            .location((100.0, 100.0).into(), (40, 20)),
        Some((48, 62).into())
    );
    wire.write_all(&words(&[4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.drag_icon.as_ref().unwrap().offset, (-12, -18).into());
    ClientDndGrabHandler::dropped(&mut state, None, true, seat.clone());
    assert!(state.drag_icon.is_none());
    ClientDndGrabHandler::started(&mut state, None, Some(surface.clone()), seat.clone());
    ClientDndGrabHandler::dropped(&mut state, None, false, seat.clone());
    assert!(state.drag_icon.is_none());
    ClientDndGrabHandler::started(&mut state, None, Some(surface), seat);
    wire.write_all(&words(&[4, 8 << 16]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.drag_icon.is_none());
    Ok(())
}
