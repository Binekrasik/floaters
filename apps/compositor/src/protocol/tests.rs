//! Raw Wayland transactions exercise callback selection without a GPU or client toolkit.
use super::*;
use smithay::{
    backend::renderer::element::{
        RenderElementPresentationState, RenderElementState, RenderElementStates,
    },
    reexports::{calloop::EventLoop, wayland_server::Display},
};
use std::{
    collections::HashMap,
    io::{Read, Write},
    os::unix::net::UnixStream,
};

type Globals = HashMap<Vec<u8>, u32>;

mod decorations;
mod event_versions;
mod exit_prompt;
mod initial_state;
mod interaction_isolation;
mod parents;
mod pointer_constraints;
mod popups;
mod presentation_timing;
mod resizing;
mod responsiveness;
mod session_lock;
mod shell_surface;
mod show_desktop;
mod stylus;
mod surface_scale;
mod switcher;
mod switcher_content;
mod tiling;
mod toplevel_drag;
mod toplevel_icon;
mod viewporter;
mod window_actions;
mod wlr_screencopy;
mod xdg_output;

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

fn bind_global(
    wire: &mut UnixStream,
    globals: &Globals,
    name: &str,
    version: u32,
    id: u32,
) -> anyhow::Result<()> {
    let mut interface = name.as_bytes().to_vec();
    interface.push(0);
    let length = u32::try_from(interface.len())?;
    interface.resize(interface.len().next_multiple_of(4), 0);
    let size = u32::try_from(interface.len())? + 24;
    let mut bind = words(&[
        2,
        size << 16,
        *globals.get(name.as_bytes()).expect("advertised global"),
        length,
    ]);
    bind.extend_from_slice(&interface);
    bind.extend_from_slice(&words(&[version, id]));
    wire.write_all(&bind)?;
    Ok(())
}

fn client_surface(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<(UnixStream, WlSurface, Globals)> {
    client_surface_as(display, state, client_data())
}

fn client_surface_as(
    display: &mut Display<State>,
    state: &mut State,
    data: Arc<ClientState>,
) -> anyhow::Result<(UnixStream, WlSurface, Globals)> {
    let (server, mut wire) = UnixStream::pair()?;
    wire.set_nonblocking(true)?;
    let client = display.handle().insert_client(server, data)?;
    wire.write_all(&words(&[1, (12 << 16) | 1, 2]))?;
    display.dispatch_clients(state)?;
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    let mut remaining = events.as_slice();
    let mut globals = Globals::new();
    let mut cursor_shape = false;
    while remaining.len() >= 8 {
        let size = usize::try_from(u32::from_ne_bytes(remaining[4..8].try_into()?) >> 16)?;
        let event = &remaining[..size];
        let length = usize::try_from(u32::from_ne_bytes(event[12..16].try_into()?))?;
        let name = &event[16..16 + length - 1];
        assert_ne!(name, b"wp_presentation");
        globals.insert(name.to_vec(), u32::from_ne_bytes(event[8..12].try_into()?));
        cursor_shape |= name == b"wp_cursor_shape_manager_v1";
        remaining = &remaining[size..];
    }
    assert!(cursor_shape, "named cursor protocol must be advertised");
    bind_global(&mut wire, &globals, "wl_compositor", 5, 3)?;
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
    Ok((wire, surface, globals))
}

#[test]
fn unfinished_client_commit_keeps_its_current_state_and_other_clients_progress()
-> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut busy_wire, busy, _) = client_surface(&mut display, &mut state)?;
    let (mut ready_wire, ready, _) = client_surface(&mut display, &mut state)?;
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
        let (mut wire, surface, _) = client_surface(&mut display, &mut state)?;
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
    let (mut wire, surface, _) = client_surface(&mut display, &mut state)?;
    compositor::give_role(
        &surface,
        smithay::wayland::selection::data_device::DND_ICON_ROLE,
    )
    .unwrap();
    let seat = state.seat.clone();
    ClientDndGrabHandler::started(&mut state, None, Some(surface.clone()), seat.clone());
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));
    state.update_pointer_cursor();
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));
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
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Default));
    ClientDndGrabHandler::started(&mut state, None, Some(surface.clone()), seat.clone());
    ClientDndGrabHandler::dropped(&mut state, None, false, seat.clone());
    assert!(state.drag_icon.is_none());
    ClientDndGrabHandler::started(&mut state, None, Some(surface), seat);
    wire.write_all(&words(&[4, 8 << 16]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.drag_icon.is_none());
    Ok(())
}

#[test]
fn dnd_shows_grabbing_cursor_unless_explicitly_hidden_during_the_drag() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, surface, _) = client_surface(&mut display, &mut state)?;
    let seat = state.seat.clone();

    // A pre-drag hidden cursor does not suppress the grabbing cursor when DnD begins.
    SeatHandler::cursor_image(&mut state, &seat, CursorImageStatus::Hidden);
    ClientDndGrabHandler::started(&mut state, None, None, seat.clone());
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    // Client cursor updates to visible shapes or surfaces during DnD keep the grabbing cursor.
    SeatHandler::cursor_image(
        &mut state,
        &seat,
        CursorImageStatus::Named(CursorIcon::Move),
    );
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));
    SeatHandler::cursor_image(&mut state, &seat, CursorImageStatus::Surface(surface));
    state.update_pointer_cursor();
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    // Explicitly hiding the cursor during DnD hides it until the client restores one or drops.
    SeatHandler::cursor_image(&mut state, &seat, CursorImageStatus::Hidden);
    assert_eq!(state.cursor, CursorImageStatus::Hidden);
    state.update_pointer_cursor();
    assert_eq!(state.cursor, CursorImageStatus::Hidden);

    // Restoring a visible cursor mid-drag brings the grabbing cursor back.
    SeatHandler::cursor_image(
        &mut state,
        &seat,
        CursorImageStatus::Named(CursorIcon::Default),
    );
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    ClientDndGrabHandler::dropped(&mut state, None, false, seat);
    assert_eq!(state.dnd_cursor, DndCursor::Inactive);
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Default));
    Ok(())
}

#[test]
fn wire_dnd_shows_grabbing_cursor_and_honors_explicit_set_cursor_hide() -> anyhow::Result<()> {
    use smithay::backend::input::ButtonState;

    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_registry_wire, _, globals) = client_surface(&mut display, &mut state)?;
    let (mut wire, _, _) = resizing::window_client(&mut display, &mut state, false)?;
    bind_global(&mut wire, &globals, "wl_data_device_manager", 3, 14)?;
    wire.write_all(&words(&[
        14,
        (16 << 16) | 1,
        15,
        6, // wl_data_device for seat 6
        14,
        12 << 16,
        16, // wl_data_source
        16,
        (12 << 16) | 2,
        2, // set_actions(move)
        3,
        12 << 16,
        17, // wl_compositor.create_surface -> drag icon surface
    ]))?;
    display.dispatch_clients(&mut state)?;

    resizing::hover(&mut state, 180.0, 180.0);
    state.button(0x110, ButtonState::Pressed, 2);
    let serial = state
        .seat
        .get_pointer()
        .unwrap()
        .with_grab(|serial, _| serial)
        .unwrap();
    // wl_data_device#15.start_drag(source=16, origin=4, icon=17, serial)
    wire.write_all(&words(&[15, 24 << 16, 16, 4, 17, serial.into()]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.drag_icon.is_some());
    assert_eq!(state.dnd_cursor, DndCursor::Grabbing);
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    state.motion((200.0, 200.0).into(), 3);
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

    // Drag source explicitly hides the cursor during the grab: wl_pointer#7.set_cursor(serial, nil, 0, 0).
    wire.write_all(&words(&[7, 24 << 16, serial.into(), 0, 0, 0]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.dnd_cursor, DndCursor::Hidden);
    assert_eq!(state.cursor, CursorImageStatus::Hidden);

    state.motion((220.0, 210.0).into(), 4);
    assert_eq!(state.cursor, CursorImageStatus::Hidden);

    state.button(0x110, ButtonState::Released, 5);
    assert_eq!(state.dnd_cursor, DndCursor::Inactive);
    assert!(state.drag_icon.is_none());
    Ok(())
}

#[test]
fn implicit_pointer_grab_tracks_a_moving_origin_without_changing_target() -> anyhow::Result<()> {
    use smithay::{
        backend::input::ButtonState,
        input::pointer::{ButtonEvent, MotionEvent},
    };

    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, globals) = client_surface(&mut display, &mut state)?;
    let (_other_wire, other, _) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wl_seat", 5, 6)?;
    wire.write_all(&words(&[6, 12 << 16, 7]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    drain(&mut wire)?;

    let pointer = state.seat.get_pointer().expect("test pointer");
    pointer.motion(
        &mut state,
        Some((surface.clone(), (100.0, 100.0).into())),
        &MotionEvent {
            location: (120.0, 130.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: 1,
        },
    );
    pointer.button(
        &mut state,
        &ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time: 1,
            button: 0x110,
            state: ButtonState::Pressed,
        },
    );
    let motions = [
        (
            Some((surface.clone(), (150.0, 130.0).into())),
            (170.0, 160.0),
            (20, 30),
        ),
        (None, (180.0, 170.0), (30, 40)),
        (
            Some((other, (800.0, 500.0).into())),
            (900.0, 600.0),
            (750, 470),
        ),
    ];
    for (focus, location, (local_x, local_y)) in motions {
        pointer.motion(
            &mut state,
            focus,
            &MotionEvent {
                location: location.into(),
                serial: SERIAL_COUNTER.next_serial(),
                time: 2,
            },
        );
        pointer.frame(&mut state);
        display.flush_clients()?;
        let events = drain(&mut wire)?;
        assert!(
            events.windows(20).any(|event| {
                event == words(&[7, (20 << 16) | 2, 2, local_x * 256, local_y * 256])
            }),
            "motion must use the grabbed window's current origin"
        );
        assert_eq!(pointer.current_focus(), Some(surface.clone()));
        assert_eq!(pointer.current_location(), location.into());
        assert_eq!(
            pointer.grab_start_data().expect("button is held").focus,
            Some((surface.clone(), (100.0, 100.0).into())),
            "the original press data must remain intact"
        );
    }
    Ok(())
}

#[test]
fn a_titlebar_subsurface_can_move_its_toplevel_only_with_the_active_press_serial()
-> anyhow::Result<()> {
    use smithay::{backend::input::ButtonState, input::pointer::MotionEvent};

    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, root, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "xdg_wm_base", 1, 6)?;
    bind_global(&mut wire, &globals, "wl_subcompositor", 1, 7)?;
    wire.write_all(&words(&[
        6,
        (16 << 16) | 2,
        8,
        4,
        8,
        (12 << 16) | 1,
        9,
        3,
        12 << 16,
        10,
        7,
        (20 << 16) | 1,
        11,
        10,
        4,
    ]))?;
    display.dispatch_clients(&mut state)?;
    let child = root
        .client()
        .expect("connected client")
        .object_from_protocol_id::<WlSurface>(&display.handle(), 10)?;
    let output = floaters_core::OutputId(0);
    state
        .policy
        .add_output(output, Rect::new(0, 0, 1280, 800)?)?;
    let geometry = Rect::new(100, 100, 400, 300)?;
    let id = state
        .policy
        .create_window(output, state.policy.workspace(), geometry)?;
    let toplevel = state.pending_windows.pop().expect("created toplevel");
    state.windows.insert(
        id,
        ManagedWindow {
            id,
            external_id: 1,
            surface: WindowSurface::Wayland(toplevel),
            last_frame_size: None,
            decoration: Decoration::new(),
            snapshot: crate::animations::Snapshot::default(),
            probe: crate::responsiveness::Probe::default(),
            foreign_toplevel: None,
        },
    );
    let pointer = state.seat.get_pointer().expect("test pointer");
    state.pointer_location = (120.0, 120.0).into();
    pointer.motion(
        &mut state,
        Some((child.clone(), (100.0, 100.0).into())),
        &MotionEvent {
            location: (120.0, 120.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: 1,
        },
    );
    state.button(0x110, ButtonState::Pressed, 1);
    let serial = pointer
        .with_grab(|serial, _| serial)
        .expect("client press grab");
    state.start_client_interaction(&root, SERIAL_COUNTER.next_serial(), None);
    assert!(
        state.interaction.is_none(),
        "reject a serial that did not start the grab"
    );
    state.start_client_interaction(&root, serial, None);
    assert!(
        state.interaction.is_some(),
        "accept a press on the toplevel's own subsurface"
    );
    state.button(0x110, ButtonState::Released, 2);
    assert!(state.interaction.is_none());
    assert!(!pointer.is_grabbed());
    state.start_client_interaction(&root, serial, None);
    assert!(
        state.interaction.is_none(),
        "reject a serial after its button was released"
    );
    Ok(())
}
