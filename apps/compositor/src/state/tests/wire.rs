//! Clients that speak the wire protocol by hand, and a mapped window driven by one.
use crate::state::tests::*;
use smithay::{
    input::pointer::MotionEvent,
    reexports::{
        rustix::{self, fs, net},
        wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
    },
    utils::SERIAL_COUNTER,
    wayland::compositor,
};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd, sync::Arc};

pub(super) type Globals = HashMap<Vec<u8>, u32>;

pub(super) fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_ne_bytes()).collect()
}
pub(super) fn drain(stream: &mut UnixStream) -> std::io::Result<Vec<u8>> {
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

pub(super) fn bind_global(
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

pub(super) fn client_surface(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<(UnixStream, WlSurface, Globals)> {
    client_surface_as(display, state, client_data())
}

pub(super) fn client_surface_as(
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

/// Splits `bytes` into `(object, opcode, payload)` events.
pub(super) fn events(bytes: &[u8]) -> anyhow::Result<Vec<(u32, u16, Vec<u8>)>> {
    let mut remaining = bytes;
    let mut events = Vec::new();
    while remaining.len() >= 8 {
        let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
        let size = usize::try_from(header >> 16)?;
        let object = u32::from_ne_bytes(remaining[0..4].try_into()?);
        events.push((
            object,
            u16::try_from(header & 0xffff)?,
            remaining[8..size].to_vec(),
        ));
        remaining = &remaining[size..];
    }
    Ok(events)
}

pub(super) fn window_client(
    display: &mut Display<State>,
    state: &mut State,
    decorated: bool,
) -> anyhow::Result<(UnixStream, WlSurface, WindowId)> {
    let (mut wire, surface, globals) = client_surface(display, state)?;
    bind_global(&mut wire, &globals, "wl_seat", 5, 6)?;
    wire.write_all(&words(&[6, 12 << 16, 7]))?;
    bind_global(&mut wire, &globals, "xdg_wm_base", 1, 8)?;
    wire.write_all(&words(&[8, (16 << 16) | 2, 9, 4, 9, (12 << 16) | 1, 10]))?;
    bind_global(&mut wire, &globals, "wl_shm", 1, 11)?;
    display.dispatch_clients(state)?;
    let toplevel = state.pending_windows.pop().expect("test toplevel");
    toplevel.with_pending_state(|pending| {
        pending.decoration_mode = decorated.then_some(Mode::ServerSide);
    });
    let serial = toplevel.send_configure();
    wire.write_all(&words(&[9, (12 << 16) | 4, serial.into()]))?;
    let fd = fs::memfd_create(c"resize-test", fs::MemfdFlags::CLOEXEC)?;
    fs::ftruncate(&fd, 240 * 240 * 4)?;
    let fds = [fd.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = net::SendAncillaryBuffer::new(&mut space);
    assert!(ancillary.push(net::SendAncillaryMessage::ScmRights(&fds)));
    let pool = words(&[11, 16 << 16, 12, 240 * 240 * 4]);
    assert_eq!(
        net::sendmsg(
            &wire,
            &[IoSlice::new(&pool)],
            &mut ancillary,
            net::SendFlags::empty()
        )?,
        pool.len()
    );
    wire.write_all(&words(&[
        12,
        32 << 16,
        13,
        0,
        240,
        240,
        960,
        0,
        9,
        (24 << 16) | 3,
        20,
        20,
        200,
        200,
        4,
        (20 << 16) | 1,
        13,
        0,
        0,
        4,
        (8 << 16) | 6,
    ]))?;
    display.dispatch_clients(state)?;
    let output = floaters_core::OutputId(1);
    state
        .policy
        .add_output(output, Rect::new(0, 0, 1280, 800)?)?;
    let id = state.policy.create_window(
        output,
        state.policy.workspace(),
        Rect::new(100, 100, 200, 200)?,
    )?;
    state.windows.insert(
        id,
        ManagedWindow {
            id,
            external_id: 1,
            surface: WindowSurface::Wayland(toplevel),
            last_frame_size: None,
            decoration: Decoration::new(),
            snapshot: crate::animation::Snapshot::default(),
            settled_behind: false,
            probe: crate::window::responsiveness::Probe::default(),
            foreign_toplevel: None,
        },
    );
    state.focus(id);
    // These protocol fixtures use settled geometry; animation behavior has separate tests.
    state.animations.finish();
    display.flush_clients()?;
    drain(&mut wire)?;
    Ok((wire, surface, id))
}

pub(super) fn hover(state: &mut State, x: f64, y: f64) -> Serial {
    state.pointer_location = (x, y).into();
    let focus = state.pointer_motion_focus();
    let serial = SERIAL_COUNTER.next_serial();
    state.seat.get_pointer().expect("test pointer").motion(
        state,
        focus,
        &MotionEvent {
            location: (x, y).into(),
            serial,
            time: 1,
        },
    );
    state.update_pointer_cursor();
    serial
}

pub(super) fn pending_serial(state: &State, id: WindowId) -> Option<Serial> {
    let surface = state
        .windows
        .get(&id)
        .expect("test window")
        .surface
        .wl_surface();
    compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
            .expect("test toplevel data")
            .lock()
            .expect("test toplevel lock")
            .pending_configures()
            .last()
            .map(|configure| configure.serial)
    })
}

pub(super) fn commit_geometry(
    display: &mut Display<State>,
    state: &mut State,
    wire: &mut UnixStream,
    serial: Option<Serial>,
    geometry: [u32; 4],
) -> anyhow::Result<()> {
    if let Some(serial) = serial {
        wire.write_all(&words(&[9, (12 << 16) | 4, serial.into()]))?;
    }
    wire.write_all(&words(&[
        9,
        (24 << 16) | 3,
        geometry[0],
        geometry[1],
        geometry[2],
        geometry[3],
        4,
        (8 << 16) | 6,
    ]))?;
    display.dispatch_clients(state)?;
    Ok(())
}

pub(super) fn request_client_move(
    display: &mut Display<State>,
    state: &mut State,
    wire: &mut UnixStream,
) -> anyhow::Result<()> {
    let serial = state
        .seat
        .get_pointer()
        .expect("test pointer")
        .with_grab(|serial, _| serial)
        .expect("client press grab");
    wire.write_all(&words(&[10, (16 << 16) | 5, 6, serial.into()]))?;
    display.dispatch_clients(state)?;
    Ok(())
}

/// The middle of the prompt's button labelled `label`, in global logical coordinates.
pub(super) fn prompt_button(
    state: &State,
    label: &str,
) -> smithay::utils::Point<f64, smithay::utils::Logical> {
    let prompt = state.recovery_prompt.as_ref().expect("a prompt shows");
    let button = prompt
        .dialog
        .find(label)
        .expect("the prompt has the button");
    (
        f64::from(prompt.rect.x()) + f64::from(button.x + button.width / 2.0),
        f64::from(prompt.rect.y()) + f64::from(button.y + button.height / 2.0),
    )
        .into()
}

/// Clicks the prompt's button labelled `label`.
pub(super) fn click_prompt(state: &mut State, label: &str) {
    use smithay::backend::input::ButtonState;
    state.pointer_location = prompt_button(state, label);
    state.button(0x110, ButtonState::Pressed, 2);
    state.button(0x110, ButtonState::Released, 3);
}
