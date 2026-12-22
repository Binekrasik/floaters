//! `zxdg_output_v1` reports the output's desktop area and follows changes to it.
use super::*;
use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};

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

fn ints(payload: &[u8]) -> Vec<i32> {
    payload
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| i32::from_ne_bytes(*word))
        .collect()
}

#[test]
fn xdg_output_reports_the_desktop_area_and_its_changes() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let output = Output::new(
        "HDMI-A-1".into(),
        PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "Make".into(),
            model: "Model".into(),
        },
    );
    // A landscape mode on an output rotated to portrait and raised above the origin.
    let mode = Mode {
        size: (1920, 1080).into(),
        refresh: 60_000,
    };
    output.change_current_state(
        Some(mode),
        Some(smithay::utils::Transform::_90),
        None,
        Some((1920, -509).into()),
    );
    let _global = output.create_global::<State>(&display.handle());
    state.test_output_area = Some((
        floaters_core::OutputId(1),
        Rect::new(1920, -509, 1080, 1920)?,
    ));

    let (server, mut wire) = UnixStream::pair()?;
    wire.set_nonblocking(true)?;
    display.handle().insert_client(server, client_data())?;
    wire.write_all(&words(&[1, (12 << 16) | 1, 2]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let mut globals = Globals::new();
    for (_, _, payload) in events(&drain(&mut wire)?)? {
        let length = usize::try_from(u32::from_ne_bytes(payload[4..8].try_into()?))?;
        globals.insert(
            payload[8..8 + length - 1].to_vec(),
            u32::from_ne_bytes(payload[0..4].try_into()?),
        );
    }
    bind_global(&mut wire, &globals, "wl_output", 4, 3)?;
    bind_global(&mut wire, &globals, "zxdg_output_manager_v1", 3, 4)?;
    // zxdg_output_manager_v1.get_xdg_output(new_id 5, wl_output 3)
    wire.write_all(&words(&[4, (16 << 16) | 1, 5, 3]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let received = events(&drain(&mut wire)?)?;
    let xdg = |opcode: u16| {
        received
            .iter()
            .find(|event| (event.0, event.1) == (5, opcode))
            .map(|event| event.2.clone())
    };
    assert_eq!(xdg(0).map(|payload| ints(&payload)), Some(vec![1920, -509]));
    assert_eq!(xdg(1).map(|payload| ints(&payload)), Some(vec![1080, 1920]));
    assert!(xdg(3).is_some(), "name");
    assert!(xdg(4).is_some(), "description");
    let last = received.last().expect("events");
    assert_eq!((last.0, last.1), (3, 2), "wl_output.done closes the update");

    // An overscan inset shrinks the area without moving the output.
    state.test_output_area = Some((
        floaters_core::OutputId(1),
        Rect::new(1920, -509, 972, 1728)?,
    ));
    state.update_xdg_outputs();
    display.flush_clients()?;
    let received = events(&drain(&mut wire)?)?;
    assert_eq!(received.len(), 2, "{received:?}");
    assert_eq!((received[0].0, received[0].1), (5, 1));
    assert_eq!(ints(&received[0].2), [972, 1728]);
    assert_eq!((received[1].0, received[1].1), (3, 2));

    state.update_xdg_outputs();
    display.flush_clients()?;
    assert!(drain(&mut wire)?.is_empty(), "unchanged areas send nothing");
    Ok(())
}
