//! The stylus dot hides while the client beneath hides its cursor, on either stylus route.
use crate::{
    input::stylus::{StylusAxes, synthetic_tablet, synthetic_tool},
    state::tests::*,
};
use smithay::input::SeatHandler;

fn stylus_to(state: &mut State, x: f64, y: f64) {
    state.stylus_motion(
        synthetic_tablet(),
        synthetic_tool(),
        (x, y).into(),
        StylusAxes::default(),
        1,
    );
}

#[test]
fn stylus_dot_hides_with_the_pointer_cursor_of_a_client_without_tablet_support()
-> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _, _) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));

    stylus_to(&mut state, 200.0, 200.0);
    assert!(state.stylus.drives_pointer);
    assert!(state.stylus.bounds().is_some());
    state.cursor_image(&state.seat.clone(), CursorImageStatus::Hidden);
    assert!(
        state.stylus.bounds().is_none(),
        "a client that hides its pointer cursor hides the stylus dot"
    );
    stylus_to(&mut state, 600.0, 500.0);
    assert!(
        state.stylus.bounds().is_some(),
        "the desktop shows the dot again"
    );
    stylus_to(&mut state, 200.0, 200.0);
    state.cursor_image(&state.seat.clone(), CursorImageStatus::default_named());
    assert!(state.stylus.bounds().is_some());
    Ok(())
}

#[test]
fn the_mouse_takes_the_pointer_back_where_it_left_it() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _, _) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));

    state.motion((900.0, 600.0).into(), 1);
    stylus_to(&mut state, 200.0, 200.0);
    stylus_to(&mut state, 250.0, 220.0);
    assert_eq!(state.pointer_location, (250.0, 220.0).into());
    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (250.0, 220.0).into(),
        false,
        StylusAxes::default(),
        2,
    );
    state.reveal_pointer();
    assert!(!state.stylus.drives_pointer);
    assert_eq!(
        state.pointer_location,
        (900.0, 600.0).into(),
        "the mouse resumes from its own position, not the pen's"
    );
    Ok(())
}

/// A window client with a tablet seat, and the stylus over its window at (200, 200). Returns
/// the client's wire and its `zwp_tablet_tool_v2` id; the client's next free id is 17.
fn tablet_client(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<(UnixStream, u32)> {
    let (mut wire, _, _) = window_client(display, state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let globals = {
        // window_client consumed the registry events; list the globals again.
        wire.write_all(&words(&[1, (12 << 16) | 1, 14]))?;
        display.dispatch_clients(state)?;
        display.flush_clients()?;
        let events = drain(&mut wire)?;
        let mut remaining = events.as_slice();
        let mut globals = Globals::new();
        while remaining.len() >= 8 {
            let size = usize::try_from(u32::from_ne_bytes(remaining[4..8].try_into()?) >> 16)?;
            let event = &remaining[..size];
            if u32::from_ne_bytes(event[0..4].try_into()?) == 14 {
                let length = usize::try_from(u32::from_ne_bytes(event[12..16].try_into()?))?;
                globals.insert(
                    event[16..16 + length - 1].to_vec(),
                    u32::from_ne_bytes(event[8..12].try_into()?),
                );
            }
            remaining = &remaining[size..];
        }
        globals
    };
    bind_global(&mut wire, &globals, "zwp_tablet_manager_v2", 1, 15)?;
    // zwp_tablet_manager_v2.get_tablet_seat(new_id 16, wl_seat 6)
    wire.write_all(&words(&[15, 16 << 16, 16, 6]))?;
    display.dispatch_clients(state)?;

    stylus_to(state, 200.0, 200.0);
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    let mut remaining = events.as_slice();
    let mut tool = None;
    while remaining.len() >= 8 {
        let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
        let size = usize::try_from(header >> 16)?;
        // zwp_tablet_seat_v2.tool_added(new_id)
        if u32::from_ne_bytes(remaining[0..4].try_into()?) == 16 && header & 0xffff == 1 {
            tool = Some(u32::from_ne_bytes(remaining[8..12].try_into()?));
        }
        remaining = &remaining[size..];
    }
    let tool = tool.expect("tablet seat announces the stylus");
    assert!(
        !state.stylus.drives_pointer,
        "a tablet client gets the stylus"
    );
    assert!(state.stylus.bounds().is_some());
    Ok((wire, tool))
}

#[test]
fn stylus_dot_hides_when_a_tablet_client_unsets_the_tool_cursor() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, tool) = tablet_client(&mut display, &mut state)?;

    // zwp_tablet_tool_v2.set_cursor(serial, null surface, 0, 0)
    wire.write_all(&words(&[tool, 24 << 16, 0, 0, 0, 0]))?;
    display.dispatch_clients(&mut state)?;
    assert!(
        state.stylus.bounds().is_none(),
        "unsetting the tool cursor hides the dot"
    );
    stylus_to(&mut state, 210.0, 210.0);
    assert!(state.stylus.bounds().is_none(), "the dot stays hidden");

    stylus_to(&mut state, 600.0, 500.0);
    assert!(
        state.stylus.bounds().is_some(),
        "leaving the client shows the dot"
    );
    stylus_to(&mut state, 200.0, 200.0);
    assert!(
        state.stylus.bounds().is_some(),
        "the tool cursor is undefined again after proximity_in"
    );
    Ok(())
}

#[test]
fn a_tablet_client_cursor_surface_replaces_the_dot_until_destroyed() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, tool) = tablet_client(&mut display, &mut state)?;
    let dot = state.stylus.bounds();

    wire.write_all(&words(&[
        // wl_compositor.create_surface(new_id 17)
        3,
        12 << 16,
        17,
        // wl_shm_pool.create_buffer(new_id 18, offset 0, 16x16, stride 960, argb8888)
        12,
        32 << 16,
        18,
        0,
        16,
        16,
        960,
        0,
        // wl_surface.attach(buffer 18, 0, 0) and commit
        17,
        (20 << 16) | 1,
        18,
        0,
        0,
        17,
        (8 << 16) | 6,
        // zwp_tablet_tool_v2.set_cursor(serial, surface 17, hotspot 5, 7)
        tool,
        24 << 16,
        0,
        17,
        5,
        7,
    ]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        state.stylus.cursor_surface().map(|(_, location)| location),
        Some((195, 193).into()),
        "the cursor surface is drawn with its hotspot at the stylus"
    );
    assert_eq!(
        state.stylus.bounds(),
        Some(smithay::utils::Rectangle::new(
            (195, 193).into(),
            (16, 16).into()
        ))
    );
    stylus_to(&mut state, 210.0, 210.0);
    assert_eq!(
        state.stylus.bounds(),
        Some(smithay::utils::Rectangle::new(
            (205, 203).into(),
            (16, 16).into()
        ))
    );

    // wl_surface.destroy
    wire.write_all(&words(&[17, 8 << 16]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.stylus.cursor_surface().is_none());
    assert_eq!(
        state.stylus.bounds().map(|bounds| bounds.size),
        dot.map(|bounds| bounds.size),
        "a destroyed cursor surface gives way to the dot"
    );
    Ok(())
}

#[test]
fn stylus_acceleration_slows_slow_strokes_until_the_pen_leaves_proximity() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let pen = |state: &mut State, x: f64, time: u32| {
        state.stylus_motion(
            synthetic_tablet(),
            synthetic_tool(),
            (x, 300.0).into(),
            StylusAxes::default(),
            time,
        );
    };

    state.stylus.acceleration.enabled = true;
    pen(&mut state, 200.0, 0);
    // 20 logical pixels per second, well below the threshold.
    for step in 1..=250 {
        pen(&mut state, 200.0 + f64::from(step) * 0.08, step * 4);
    }
    let slowed = state.pointer_location.x - 200.0;
    assert!(
        slowed > 10.0 && slowed < 18.0,
        "a 20 px slow stroke moves the cursor {slowed} px"
    );

    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (0.0, 0.0).into(),
        false,
        StylusAxes::default(),
        1100,
    );
    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (500.0, 300.0).into(),
        true,
        StylusAxes::default(),
        1200,
    );
    pen(&mut state, 500.0, 1204);
    assert!(
        (state.pointer_location.x - 500.0).abs() < 1e-9,
        "entering proximity puts the cursor under the pen"
    );

    state.stylus.acceleration.enabled = false;
    pen(&mut state, 200.0, 1300);
    pen(&mut state, 201.0, 1350);
    assert!((state.pointer_location.x - 201.0).abs() < 1e-9);
    Ok(())
}
