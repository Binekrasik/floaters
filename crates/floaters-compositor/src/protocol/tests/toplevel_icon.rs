//! Wire tests for `xdg_toplevel_icon_v1` and IPC icon propagation.
use super::{resizing::window_client, *};
use smithay::reexports::rustix::{self, fs, net};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd, path::Path};

fn bind_on_registry(
    wire: &mut UnixStream,
    registry_id: u32,
    global_name: u32,
    interface: &str,
    version: u32,
    new_id: u32,
) -> anyhow::Result<()> {
    let mut bytes = interface.as_bytes().to_vec();
    bytes.push(0);
    let len = u32::try_from(bytes.len())?;
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    let size = u32::try_from(bytes.len())? + 24;
    let mut bind = words(&[registry_id, size << 16, global_name, len]);
    bind.extend_from_slice(&bytes);
    bind.extend_from_slice(&words(&[version, new_id]));
    wire.write_all(&bind)?;
    Ok(())
}

fn discover_global(
    wire: &mut UnixStream,
    display: &mut Display<State>,
    state: &mut State,
    registry_id: u32,
    interface: &str,
) -> anyhow::Result<u32> {
    wire.write_all(&words(&[1, (12 << 16) | 1, registry_id]))?;
    display.dispatch_clients(state)?;
    display.flush_clients()?;
    let events = drain(wire)?;
    let mut remaining = events.as_slice();
    while remaining.len() >= 8 {
        let object = u32::from_ne_bytes(remaining[0..4].try_into()?);
        let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
        let opcode = header & 0xffff;
        let size = usize::try_from(header >> 16)?;
        if object == registry_id && opcode == 0 && size >= 16 {
            let len = usize::try_from(u32::from_ne_bytes(remaining[12..16].try_into()?))?;
            if &remaining[16..16 + len - 1] == interface.as_bytes() {
                return Ok(u32::from_ne_bytes(remaining[8..12].try_into()?));
            }
        }
        remaining = &remaining[size..];
    }
    anyhow::bail!("global {interface} was not advertised")
}

fn send_shm_buffer(
    wire: &mut UnixStream,
    shm_id: u32,
    pool_id: u32,
    buffer_id: u32,
    width: u32,
    height: u32,
    pixel_argb: u32,
) -> anyhow::Result<()> {
    let stride = width * 4;
    let total = usize::try_from(stride * height)?;
    let fd = fs::memfd_create(c"icon-test", fs::MemfdFlags::CLOEXEC)?;
    let mut pixels = Vec::with_capacity(total);
    for _ in 0..(width * height) {
        pixels.extend_from_slice(&pixel_argb.to_ne_bytes());
    }
    let mut written = 0;
    while written < pixels.len() {
        written += rustix::io::write(&fd, &pixels[written..])?;
    }
    let fds = [fd.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = net::SendAncillaryBuffer::new(&mut space);
    assert!(ancillary.push(net::SendAncillaryMessage::ScmRights(&fds)));
    let pool = words(&[shm_id, 16 << 16, pool_id, u32::try_from(total)?]);
    assert_eq!(
        net::sendmsg(
            &*wire,
            &[IoSlice::new(&pool)],
            &mut ancillary,
            net::SendFlags::empty()
        )?,
        pool.len()
    );
    // wl_shm_pool.create_buffer(id, offset=0, width, height, stride, format=0 Argb8888)
    wire.write_all(&words(&[
        pool_id,
        32 << 16,
        buffer_id,
        0,
        width,
        height,
        stride,
        0,
    ]))?;
    Ok(())
}

fn wl_string_request(object: u32, opcode: u32, text: &str) -> anyhow::Result<Vec<u8>> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    let len = u32::try_from(bytes.len())?;
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    let size = u32::try_from(bytes.len())? + 12;
    let mut packet = words(&[object, (size << 16) | opcode, len]);
    packet.extend_from_slice(&bytes);
    Ok(packet)
}

fn has_error(events: &[u8], object_id: u32, code: u32) -> bool {
    let mut remaining = events;
    while remaining.len() >= 16 {
        let object = u32::from_ne_bytes(remaining[0..4].try_into().expect("obj"));
        let header = u32::from_ne_bytes(remaining[4..8].try_into().expect("hdr"));
        let opcode = header & 0xffff;
        let size = usize::try_from(header >> 16).expect("size");
        if size < 8 || size > remaining.len() {
            break;
        }
        if object == 1 && opcode == 0 {
            let err_obj = u32::from_ne_bytes(remaining[8..12].try_into().expect("err obj"));
            let err_code = u32::from_ne_bytes(remaining[12..16].try_into().expect("err code"));
            if err_obj == object_id && err_code == code {
                return true;
            }
        }
        remaining = &remaining[size..];
    }
    false
}

#[test]
fn toplevel_icon_advertises_sizes_encodes_shm_png_and_exposes_in_ipc_snapshot() -> anyhow::Result<()>
{
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, _id) = window_client(&mut display, &mut state, false)?;
    // window_client uses client IDs 1..=13; next sequential IDs are 14..
    // 14=registry, 15=icon_manager, 16=shm_pool, 17=shm_buffer, 18=icon.
    let global = discover_global(
        &mut wire,
        &mut display,
        &mut state,
        14,
        "xdg_toplevel_icon_manager_v1",
    )?;
    bind_on_registry(&mut wire, 14, global, "xdg_toplevel_icon_manager_v1", 1, 15)?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    let mut sizes = Vec::new();
    let mut saw_done = false;
    let mut remaining = events.as_slice();
    while remaining.len() >= 8 {
        let object = u32::from_ne_bytes(remaining[0..4].try_into()?);
        let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
        let opcode = header & 0xffff;
        let size = usize::try_from(header >> 16)?;
        if object == 15 && opcode == 0 && size == 12 {
            sizes.push(i32::from_ne_bytes(remaining[8..12].try_into()?));
        } else if object == 15 && opcode == 1 {
            saw_done = true;
        }
        remaining = &remaining[size..];
    }
    assert!(saw_done, "manager must send done event after bind");
    assert!(
        sizes.contains(&64),
        "preferred icon sizes must include 64px"
    );

    // Create a 32x32 green ARGB icon buffer (matching how SDL3/Minecraft attaches its icon).
    send_shm_buffer(&mut wire, 11, 16, 17, 32, 32, 0xff44_aa22)?;
    // create_icon(id=18), add_buffer(buffer=17, scale=1), set_icon(toplevel=10, icon=18),
    // immediately destroy icon 18 and buffer 17 (as SDL3 does), then commit surface 4.
    wire.write_all(&words(&[
        15,
        (12 << 16) | 1,
        18,
        18,
        (16 << 16) | 2,
        17,
        1,
        15,
        (16 << 16) | 2,
        10,
        18,
        18,
        8 << 16,
        17,
        8 << 16,
        4,
        (8 << 16) | 6,
    ]))?;
    display.dispatch_clients(&mut state)?;

    let snap = crate::ipc::snapshot(&state);
    assert_eq!(snap.windows.len(), 1);
    let icon_path = snap.windows[0]
        .icon_path
        .as_deref()
        .expect("committed SHM icon must appear in IPC snapshot");
    assert!(
        Path::new(icon_path).is_file(),
        "encoded PNG file must exist on disk at {icon_path}"
    );
    let png = std::fs::read(icon_path)?;
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "cached icon must be a PNG");

    // Resetting with set_icon(toplevel=10, icon=0) + commit clears the icon.
    wire.write_all(&words(&[15, (16 << 16) | 2, 10, 0, 4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    let snap = crate::ipc::snapshot(&state);
    assert_eq!(snap.windows[0].icon_path, None);
    assert_eq!(snap.windows[0].icon_name, None);
    Ok(())
}

#[test]
fn toplevel_icon_set_name_and_protocol_errors_do_not_panic() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;

    // Named icon + immutable error after set_icon must post error 1 without panicking.
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, _id) = window_client(&mut display, &mut state, false)?;
    let global = discover_global(
        &mut wire,
        &mut display,
        &mut state,
        14,
        "xdg_toplevel_icon_manager_v1",
    )?;
    bind_on_registry(&mut wire, 14, global, "xdg_toplevel_icon_manager_v1", 1, 15)?;
    wire.write_all(&words(&[15, (12 << 16) | 1, 16]))?;
    wire.write_all(&wl_string_request(16, 1, "minecraft-grass")?)?;
    wire.write_all(&words(&[15, (16 << 16) | 2, 10, 16, 4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    let snap = crate::ipc::snapshot(&state);
    assert_eq!(
        snap.windows[0].icon_name.as_deref(),
        Some("minecraft-grass")
    );
    // Mutating the already-assigned icon must post Immutable (code 2) on icon 16.
    wire.write_all(&wl_string_request(16, 1, "mutated")?)?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    assert!(
        has_error(&drain(&mut wire)?, 16, 2),
        "mutating assigned icon must post Immutable (2)"
    );

    // Non-square buffer must post InvalidBuffer (code 1) on icon 18.
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, _id) = window_client(&mut display, &mut state, false)?;
    let global = discover_global(
        &mut wire,
        &mut display,
        &mut state,
        14,
        "xdg_toplevel_icon_manager_v1",
    )?;
    bind_on_registry(&mut wire, 14, global, "xdg_toplevel_icon_manager_v1", 1, 15)?;
    send_shm_buffer(&mut wire, 11, 16, 17, 32, 16, 0xff11_2233)?;
    wire.write_all(&words(&[15, (12 << 16) | 1, 18, 18, (16 << 16) | 2, 17, 1]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    assert!(
        has_error(&drain(&mut wire)?, 18, 1),
        "non-square buffer must post InvalidBuffer (1)"
    );

    // Destroying a buffer while the icon is still alive must post NoBuffer (code 3) on icon 18.
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, _id) = window_client(&mut display, &mut state, false)?;
    let global = discover_global(
        &mut wire,
        &mut display,
        &mut state,
        14,
        "xdg_toplevel_icon_manager_v1",
    )?;
    bind_on_registry(&mut wire, 14, global, "xdg_toplevel_icon_manager_v1", 1, 15)?;
    send_shm_buffer(&mut wire, 11, 16, 17, 16, 16, 0xff11_2233)?;
    wire.write_all(&words(&[
        15,
        (12 << 16) | 1,
        18,
        18,
        (16 << 16) | 2,
        17,
        1,
        17,
        8 << 16,
    ]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    assert!(
        has_error(&drain(&mut wire)?, 18, 3),
        "destroying attached icon buffer before icon must post NoBuffer (3)"
    );
    Ok(())
}

/// Wine replaces a window's icon by destroying the assigned icon's buffers first and the icon
/// object after, which games do on every fullscreen change.
#[test]
fn destroying_the_buffer_of_an_assigned_icon_keeps_the_client() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, _id) = window_client(&mut display, &mut state, false)?;
    let global = discover_global(
        &mut wire,
        &mut display,
        &mut state,
        14,
        "xdg_toplevel_icon_manager_v1",
    )?;
    bind_on_registry(&mut wire, 14, global, "xdg_toplevel_icon_manager_v1", 1, 15)?;
    send_shm_buffer(&mut wire, 11, 16, 17, 16, 16, 0xff11_2233)?;
    // create_icon(18), add_buffer(17), set_icon, commit.
    wire.write_all(&words(&[15, (12 << 16) | 1, 18]))?;
    wire.write_all(&words(&[18, (16 << 16) | 2, 17, 1]))?;
    wire.write_all(&words(&[15, (16 << 16) | 2, 10, 18, 4, (8 << 16) | 6]))?;
    // Destroy the buffer, then clear the icon and destroy its object.
    wire.write_all(&words(&[17, 8 << 16]))?;
    wire.write_all(&words(&[15, (16 << 16) | 2, 10, 0, 18, 8 << 16]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    assert!(
        !has_error(&drain(&mut wire)?, 18, 3),
        "an assigned icon no longer needs its buffers"
    );
    assert_eq!(state.windows.len(), 1, "the client stays connected");
    Ok(())
}
