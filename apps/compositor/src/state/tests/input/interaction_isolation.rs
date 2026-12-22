//! Window moves, resizes, caption holds and secure-prompt drags suppress cursor updates across
//! pointer, stylus and touch inputs.
use crate::{
    input::stylus::{StylusAxes, synthetic_tablet, synthetic_tool},
    state::tests::*,
};
use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, KeyState, TouchSlot},
    input::pointer::{AxisFrame, RelativeMotionEvent},
    output::{Output, PhysicalProperties, Subpixel},
    reexports::rustix::{self, fs, net},
};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd, sync::Arc};

/// Parses `(object_id, opcode)` pairs from a raw Wayland server-to-client byte buffer.
fn event_headers(bytes: &[u8]) -> anyhow::Result<Vec<(u32, u16)>> {
    let mut events = Vec::new();
    let mut remaining = bytes;
    while remaining.len() >= 8 {
        let object_id = u32::from_ne_bytes(remaining[0..4].try_into()?);
        let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
        let size = usize::try_from(header >> 16)?;
        let opcode = u16::try_from(header & 0xffff)?;
        anyhow::ensure!(size >= 8 && size <= remaining.len(), "truncated event");
        events.push((object_id, opcode));
        remaining = &remaining[size..];
    }
    Ok(events)
}

/// Lists the advertised Wayland globals on an already-bound client using registry id `registry_id`.
fn list_globals(
    display: &mut Display<State>,
    state: &mut State,
    wire: &mut UnixStream,
    registry_id: u32,
) -> anyhow::Result<Globals> {
    wire.write_all(&words(&[1, (12 << 16) | 1, registry_id]))?;
    display.dispatch_clients(state)?;
    display.flush_clients()?;
    let events = drain(wire)?;
    let mut remaining = events.as_slice();
    let mut globals = Globals::new();
    while remaining.len() >= 8 {
        let size = usize::try_from(u32::from_ne_bytes(remaining[4..8].try_into()?) >> 16)?;
        let event = &remaining[..size];
        if u32::from_ne_bytes(event[0..4].try_into()?) == registry_id {
            let length = usize::try_from(u32::from_ne_bytes(event[12..16].try_into()?))?;
            globals.insert(
                event[16..16 + length - 1].to_vec(),
                u32::from_ne_bytes(event[8..12].try_into()?),
            );
        }
        remaining = &remaining[size..];
    }
    Ok(globals)
}

/// Binds `wl_touch` (id 15), `zwp_relative_pointer_v1` (id 17) and `zwp_tablet_tool_v2` on a
/// `window_client`. Returns the server-allocated `zwp_tablet_tool_v2` object id.
fn bind_extra_inputs(
    display: &mut Display<State>,
    state: &mut State,
    wire: &mut UnixStream,
) -> anyhow::Result<u32> {
    let globals = list_globals(display, state, wire, 14)?;
    wire.write_all(&words(&[6, (12 << 16) | 2, 15]))?;
    bind_global(wire, &globals, "zwp_relative_pointer_manager_v1", 1, 16)?;
    wire.write_all(&words(&[16, (16 << 16) | 1, 17, 7]))?;
    bind_global(wire, &globals, "zwp_tablet_manager_v2", 1, 18)?;
    wire.write_all(&words(&[18, 16 << 16, 19, 6]))?;
    display.dispatch_clients(state)?;

    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (600.0, 500.0).into(),
        true,
        StylusAxes::default(),
        1,
    );
    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (600.0, 500.0).into(),
        false,
        StylusAxes::default(),
        2,
    );
    display.flush_clients()?;
    let events = drain(wire)?;
    let mut remaining = events.as_slice();
    let mut tool = None;
    while remaining.len() >= 8 {
        let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
        let size = usize::try_from(header >> 16)?;
        if u32::from_ne_bytes(remaining[0..4].try_into()?) == 19 && header & 0xffff == 1 {
            tool = Some(u32::from_ne_bytes(remaining[8..12].try_into()?));
        }
        remaining = &remaining[size..];
    }
    Ok(tool.expect("tablet seat announces synthetic tool"))
}

/// Extracts the first `u32` payload word of the last `(object_id, opcode)` event in `bytes`.
fn last_event_word(bytes: &[u8], object_id: u32, opcode: u32) -> anyhow::Result<u32> {
    let mut remaining = bytes;
    let mut found = None;
    while remaining.len() >= 8 {
        let id = u32::from_ne_bytes(remaining[0..4].try_into()?);
        let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
        let size = usize::try_from(header >> 16)?;
        if id == object_id && (header & 0xffff) == opcode {
            found = Some(u32::from_ne_bytes(remaining[8..12].try_into()?));
        }
        remaining = &remaining[size..];
    }
    Ok(found.expect("expected Wayland event"))
}

fn send_drag_noise(state: &mut State) {
    for step in 1..=4 {
        let delta = (20.0, 15.0).into();
        state.relative_motion(&RelativeMotionEvent {
            delta,
            delta_unaccel: delta,
            utime: u64::from(step) * 10_000,
        });
        state.motion(
            (
                180.0 + f64::from(step) * 20.0,
                140.0 + f64::from(step) * 15.0,
            )
                .into(),
            11 + step,
        );
    }
    if let Some(pointer) = state.seat.get_pointer() {
        pointer.axis(
            state,
            AxisFrame::new(20)
                .source(AxisSource::Wheel)
                .value(Axis::Vertical, 15.0),
        );
        pointer.frame(state);
    }
    state.button(0x111, ButtonState::Pressed, 21);
    state.button(0x111, ButtonState::Released, 22);
    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (240.0, 180.0).into(),
        true,
        StylusAxes::default(),
        23,
    );
    state.stylus_motion(
        synthetic_tablet(),
        synthetic_tool(),
        (250.0, 190.0).into(),
        StylusAxes::default(),
        24,
    );
    state.stylus_tip(
        synthetic_tablet(),
        synthetic_tool(),
        (250.0, 190.0).into(),
        true,
        StylusAxes::default(),
        25,
    );
    state.stylus_tip(
        synthetic_tablet(),
        synthetic_tool(),
        (250.0, 190.0).into(),
        false,
        StylusAxes::default(),
        26,
    );
    state.touch_down(TouchSlot::from(Some(0)), (240.0, 180.0).into(), 27);
    state.touch_motion(TouchSlot::from(Some(0)), (250.0, 190.0).into(), 28);
    state.touch_up(TouchSlot::from(Some(0)), 29);
}

#[test]
fn pointer_csd_move_and_resize_suppress_all_cursor_updates_until_release() -> anyhow::Result<()> {
    for is_resize in [false, true] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface, id) = window_client(&mut display, &mut state, false)?;
        state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
        let tool_id = bind_extra_inputs(&mut display, &mut state, &mut wire)?;

        state.motion((180.0, 140.0).into(), 10);
        state.button(0x110, ButtonState::Pressed, 11);
        let serial = state
            .seat
            .get_pointer()
            .expect("test pointer")
            .with_grab(|serial, _| serial)
            .expect("click grab");
        display.flush_clients()?;
        drain(&mut wire)?;

        if is_resize {
            wire.write_all(&words(&[10, (20 << 16) | 6, 6, serial.into(), 10]))?;
        } else {
            wire.write_all(&words(&[10, (16 << 16) | 5, 6, serial.into()]))?;
        }
        display.dispatch_clients(&mut state)?;
        assert!(state.interaction.is_some());
        display.flush_clients()?;
        let start_events = event_headers(&drain(&mut wire)?)?;
        assert!(start_events.contains(&(7, 1)), "drag must leave client");
        assert!(
            !start_events.contains(&(7, 2)),
            "drag start sends no motion"
        );

        let before = state.policy.window(id).expect("window").geometry();
        send_drag_noise(&mut state);
        let after_drag = state.policy.window(id).expect("window").geometry();
        if is_resize {
            assert_eq!(after_drag.width(), before.width() + 80);
            assert_eq!(after_drag.height(), before.height() + 60);
        } else {
            assert_eq!(after_drag.x(), before.x() + 80);
            assert_eq!(after_drag.y(), before.y() + 60);
        }

        display.flush_clients()?;
        let during = event_headers(&drain(&mut wire)?)?;
        assert!(
            !during
                .iter()
                .any(|&(obj, _)| obj == 7 || obj == 15 || obj == 17 || obj == tool_id),
            "no pointer, relative, touch or tablet events may reach client during drag: {during:?}"
        );

        state.button(0x110, ButtonState::Released, 30);
        assert!(state.interaction.is_none());
        let pointer = state.seat.get_pointer().expect("test pointer");
        assert!(!pointer.is_grabbed());
        assert_eq!(pointer.current_focus(), Some(surface));
        display.flush_clients()?;
        let release_events = event_headers(&drain(&mut wire)?)?;
        assert!(release_events.contains(&(7, 0)), "re-enters on release");
        assert!(
            !release_events.contains(&(7, 3)),
            "no stray wl_pointer.button(Released) after wl_pointer.leave"
        );
    }
    Ok(())
}

#[test]
fn modifier_move_resize_and_caption_hold_suppress_pointer_updates() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, id) = window_client(&mut display, &mut state, true)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let _tool_id = bind_extra_inputs(&mut display, &mut state, &mut wire)?;

    state.motion((180.0, 180.0).into(), 10);
    assert_eq!(
        state.seat.get_pointer().unwrap().current_focus(),
        Some(surface.clone())
    );
    state.keyboard_input((125u32 + 8).into(), KeyState::Pressed, 11);
    display.flush_clients()?;
    drain(&mut wire)?;

    state.button(0x110, ButtonState::Pressed, 12);
    assert!(state.interaction.is_some());
    display.flush_clients()?;
    assert!(event_headers(&drain(&mut wire)?)?.contains(&(7, 1)));

    state.motion((230.0, 210.0).into(), 13);
    state.relative_motion(&RelativeMotionEvent {
        delta: (50.0, 30.0).into(),
        delta_unaccel: (50.0, 30.0).into(),
        utime: 13_000,
    });
    display.flush_clients()?;
    let during = event_headers(&drain(&mut wire)?)?;
    assert!(
        !during.iter().any(|&(obj, _)| obj == 7 || obj == 17),
        "Super drag must not send pointer or relative events: {during:?}"
    );
    state.button(0x110, ButtonState::Released, 14);
    state.keyboard_input((125u32 + 8).into(), KeyState::Released, 15);
    assert!(state.interaction.is_none());

    let geom = state.policy.window(id).expect("window").geometry();
    let close_x = f64::from(geom.x()) + f64::from(geom.width()) - 20.0;
    let close_y = f64::from(geom.y()) + 16.0;
    state.motion((close_x, close_y).into(), 21);
    display.flush_clients()?;
    drain(&mut wire)?;

    state.button(0x110, ButtonState::Pressed, 22);
    assert!(state.caption_grab.is_some());
    state.motion(
        (f64::from(geom.x() + 80), f64::from(geom.y() + 100)).into(),
        23,
    );
    display.flush_clients()?;
    let caption_events = event_headers(&drain(&mut wire)?)?;
    assert!(
        !caption_events.iter().any(|&(obj, _)| obj == 7 || obj == 17),
        "holding a caption button must not hover into the window: {caption_events:?}"
    );
    state.button(0x110, ButtonState::Released, 24);
    assert!(state.caption_grab.is_none());
    assert_eq!(
        state.seat.get_pointer().unwrap().current_focus(),
        Some(surface)
    );
    Ok(())
}

#[test]
fn stylus_csd_move_suppresses_tablet_and_pointer_updates() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let tool_id = bind_extra_inputs(&mut display, &mut state, &mut wire)?;

    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (180.0, 120.0).into(),
        true,
        StylusAxes::default(),
        10,
    );
    state.stylus_tip(
        synthetic_tablet(),
        synthetic_tool(),
        (180.0, 120.0).into(),
        true,
        StylusAxes {
            pressure: Some(0.5),
            ..StylusAxes::default()
        },
        11,
    );
    display.flush_clients()?;
    let serial = last_event_word(&drain(&mut wire)?, tool_id, 8)?;

    wire.write_all(&words(&[10, (16 << 16) | 5, 6, serial]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.interaction.is_some());
    display.flush_clients()?;
    let handoff = event_headers(&drain(&mut wire)?)?;
    assert!(
        !handoff
            .iter()
            .any(|&(obj, op)| obj == 7 && (op == 0 || op == 2)),
        "stylus CSD handoff must not send spurious wl_pointer enter/motion: {handoff:?}"
    );

    let before = state.policy.window(id).expect("window").geometry();
    for step in 1..=4 {
        state.stylus_motion(
            synthetic_tablet(),
            synthetic_tool(),
            (
                180.0 + f64::from(step) * 20.0,
                120.0 + f64::from(step) * 10.0,
            )
                .into(),
            StylusAxes {
                pressure: Some(0.6),
                ..StylusAxes::default()
            },
            11 + step,
        );
    }
    let moved = state.policy.window(id).expect("window").geometry();
    assert_eq!(moved.x(), before.x() + 80);
    assert_eq!(moved.y(), before.y() + 40);

    display.flush_clients()?;
    let during = event_headers(&drain(&mut wire)?)?;
    assert!(
        !during.iter().any(|&(obj, _)| obj == 7 || obj == tool_id),
        "no pointer or tablet events during stylus drag: {during:?}"
    );
    state.stylus_tip(
        synthetic_tablet(),
        synthetic_tool(),
        (260.0, 160.0).into(),
        false,
        StylusAxes::default(),
        20,
    );
    assert!(state.interaction.is_none());
    Ok(())
}

#[test]
fn stylus_coarse_resize_suppresses_tablet_and_pointer_updates() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let tool_id = bind_extra_inputs(&mut display, &mut state, &mut wire)?;

    let geom = state.policy.window(id).expect("window").geometry();
    let band_x = f64::from(geom.x() + i32::try_from(geom.width())?) + 8.0;
    let band_y = f64::from(geom.y()) + f64::from(geom.height()) / 2.0;
    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (band_x, band_y).into(),
        true,
        StylusAxes::default(),
        21,
    );
    display.flush_clients()?;
    drain(&mut wire)?;

    state.stylus_tip(
        synthetic_tablet(),
        synthetic_tool(),
        (band_x, band_y).into(),
        true,
        StylusAxes {
            pressure: Some(0.5),
            ..StylusAxes::default()
        },
        22,
    );
    assert!(state.interaction.is_some());
    display.flush_clients()?;
    let start_resize = event_headers(&drain(&mut wire)?)?;
    assert!(
        !start_resize.iter().any(|&(obj, op)| {
            (obj == 7 && op != 1 && op != 5) || (obj == tool_id && op != 7 && op != 18)
        }),
        "stylus coarse resize start must only leave existing focus: {start_resize:?}"
    );
    state.stylus_motion(
        synthetic_tablet(),
        synthetic_tool(),
        (band_x + 40.0, band_y).into(),
        StylusAxes {
            pressure: Some(0.6),
            ..StylusAxes::default()
        },
        23,
    );
    assert_eq!(
        state.policy.window(id).expect("window").geometry().width(),
        geom.width() + 40
    );
    display.flush_clients()?;
    let resize_events = event_headers(&drain(&mut wire)?)?;
    assert!(
        !resize_events
            .iter()
            .any(|&(obj, _)| obj == 7 || obj == tool_id),
        "stylus coarse resize must not send pointer or tablet events: {resize_events:?}"
    );
    state.stylus_tip(
        synthetic_tablet(),
        synthetic_tool(),
        (band_x + 40.0, band_y).into(),
        false,
        StylusAxes::default(),
        24,
    );
    assert!(state.interaction.is_none());
    Ok(())
}

#[test]
fn stylus_pointer_emulation_csd_drag_suppresses_pointer_motion() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));

    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (180.0, 120.0).into(),
        true,
        StylusAxes::default(),
        10,
    );
    state.stylus_tip(
        synthetic_tablet(),
        synthetic_tool(),
        (180.0, 120.0).into(),
        true,
        StylusAxes {
            pressure: Some(0.5),
            ..StylusAxes::default()
        },
        11,
    );
    let serial = state
        .seat
        .get_pointer()
        .expect("test pointer")
        .with_grab(|serial, _| serial)
        .expect("pointer click grab from stylus");
    display.flush_clients()?;
    drain(&mut wire)?;

    wire.write_all(&words(&[10, (16 << 16) | 5, 6, serial.into()]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.interaction.is_some());
    display.flush_clients()?;
    assert!(event_headers(&drain(&mut wire)?)?.contains(&(7, 1)));

    let before = state.policy.window(id).expect("window").geometry();
    state.stylus_motion(
        synthetic_tablet(),
        synthetic_tool(),
        (240.0, 170.0).into(),
        StylusAxes {
            pressure: Some(0.6),
            ..StylusAxes::default()
        },
        12,
    );
    let moved = state.policy.window(id).expect("window").geometry();
    assert_eq!(moved.x(), before.x() + 60);
    assert_eq!(moved.y(), before.y() + 50);

    display.flush_clients()?;
    let during = event_headers(&drain(&mut wire)?)?;
    assert!(
        !during.iter().any(|&(obj, _)| obj == 7),
        "no wl_pointer events during pointer-emulated stylus drag: {during:?}"
    );
    state.stylus_tip(
        synthetic_tablet(),
        synthetic_tool(),
        (240.0, 170.0).into(),
        false,
        StylusAxes::default(),
        13,
    );
    assert!(state.interaction.is_none());
    assert!(!state.seat.get_pointer().unwrap().is_grabbed());
    Ok(())
}

#[test]
fn touch_csd_drag_suppresses_touch_pointer_and_stylus_updates() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let tool_id = bind_extra_inputs(&mut display, &mut state, &mut wire)?;

    state.motion((180.0, 180.0).into(), 5);
    state.touch_down(TouchSlot::from(Some(0)), (180.0, 120.0).into(), 10);
    state.touch_frame();
    display.flush_clients()?;
    let serial = last_event_word(&drain(&mut wire)?, 15, 0)?;

    wire.write_all(&words(&[10, (16 << 16) | 5, 6, serial]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let start_events = event_headers(&drain(&mut wire)?)?;
    assert!(
        start_events.contains(&(15, 1)),
        "client receives wl_touch.up"
    );
    assert!(
        start_events.contains(&(7, 1)),
        "resting pointer hover leaves"
    );

    let before = state.policy.window(id).expect("window").geometry();
    state.touch_motion(TouchSlot::from(Some(0)), (240.0, 170.0).into(), 11);
    state.touch_down(TouchSlot::from(Some(1)), (200.0, 200.0).into(), 12);
    state.touch_motion(TouchSlot::from(Some(1)), (210.0, 210.0).into(), 13);
    state.motion((220.0, 200.0).into(), 14);
    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (220.0, 200.0).into(),
        true,
        StylusAxes::default(),
        15,
    );
    state.stylus_motion(
        synthetic_tablet(),
        synthetic_tool(),
        (230.0, 210.0).into(),
        StylusAxes::default(),
        16,
    );

    let moved = state.policy.window(id).expect("window").geometry();
    assert_eq!(moved.x(), before.x() + 60);
    assert_eq!(moved.y(), before.y() + 50);

    display.flush_clients()?;
    let during = event_headers(&drain(&mut wire)?)?;
    assert!(
        !during
            .iter()
            .any(|&(obj, _)| obj == 7 || obj == 15 || obj == 17 || obj == tool_id),
        "no touch, pointer or tablet events during touch drag: {during:?}"
    );
    state.touch_up(TouchSlot::from(Some(1)), 17);
    state.touch_up(TouchSlot::from(Some(0)), 18);
    assert!(!state.touch.is_dragging());
    Ok(())
}

#[test]
fn starting_a_mouse_drag_clears_active_stylus_hover_and_client_touches() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, _) = window_client(&mut display, &mut state, true)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let tool_id = bind_extra_inputs(&mut display, &mut state, &mut wire)?;

    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        (180.0, 180.0).into(),
        true,
        StylusAxes::default(),
        10,
    );
    state.touch_down(TouchSlot::from(Some(0)), (200.0, 200.0).into(), 11);
    state.touch_frame();
    state.motion((150.0, 110.0).into(), 12);
    display.flush_clients()?;
    drain(&mut wire)?;

    state.button(0x110, ButtonState::Pressed, 13);
    assert!(state.interaction.is_some());
    display.flush_clients()?;
    let start = event_headers(&drain(&mut wire)?)?;
    assert!(
        start.contains(&(tool_id, 7)),
        "stylus receives proximity_out"
    );
    assert!(start.contains(&(15, 1)), "client touch receives up");

    state.motion((210.0, 150.0).into(), 14);
    state.stylus_motion(
        synthetic_tablet(),
        synthetic_tool(),
        (220.0, 200.0).into(),
        StylusAxes::default(),
        15,
    );
    state.touch_motion(TouchSlot::from(Some(0)), (230.0, 210.0).into(), 16);
    display.flush_clients()?;
    let during = event_headers(&drain(&mut wire)?)?;
    assert!(
        !during
            .iter()
            .any(|&(obj, _)| obj == 7 || obj == 15 || obj == tool_id),
        "no pointer, touch or tablet events while dragging: {during:?}"
    );
    state.button(0x110, ButtonState::Released, 17);
    state.touch_up(TouchSlot::from(Some(0)), 18);
    assert!(state.interaction.is_none());
    Ok(())
}

/// Connects a prompter client, maps a centered 300x200 prompt and activates secure mode.
/// Object ids on the returned wire: `wl_pointer` = 6, `wl_touch` = 7, `floaters_prompt_v1` = 12.
fn active_prompt_client(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<UnixStream> {
    let output_id = floaters_core::OutputId(1);
    let area = Rect::new(0, 0, 1280, 800)?;
    state.policy.add_output(output_id, area)?;
    state.test_output_area = Some((output_id, area));
    let output = Output::new(
        "test-out".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "test".into(),
            model: "test".into(),
        },
    );
    let mode = smithay::output::Mode {
        size: (1280, 800).into(),
        refresh: 60_000,
    };
    output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
    output.set_preferred(mode);
    state.test_layer_output = Some((output_id, area, output));

    let (server, mut wire) = UnixStream::pair()?;
    wire.set_nonblocking(true)?;
    display
        .handle()
        .insert_client(server, Arc::new(ClientState::prompter()))?;
    let globals = list_globals(display, state, &mut wire, 2)?;

    bind_global(&mut wire, &globals, "wl_compositor", 5, 3)?;
    wire.write_all(&words(&[3, 12 << 16, 4]))?;
    bind_global(&mut wire, &globals, "wl_seat", 5, 5)?;
    wire.write_all(&words(&[5, 12 << 16, 6, 5, (12 << 16) | 2, 7]))?;
    bind_global(&mut wire, &globals, "zwlr_layer_shell_v1", 4, 8)?;
    bind_global(&mut wire, &globals, "floaters_prompt_manager_v1", 1, 9)?;
    bind_global(&mut wire, &globals, "wl_shm", 1, 10)?;

    let mut ns = b"floaters-warden\0".to_vec();
    let ns_len = u32::try_from(ns.len())?;
    ns.resize(ns.len().next_multiple_of(4), 0);
    let mut req = words(&[
        8,
        (28 + u32::try_from(ns.len())?) << 16,
        11,
        4,
        0,
        3,
        ns_len,
    ]);
    req.extend_from_slice(&ns);
    wire.write_all(&req)?;
    wire.write_all(&words(&[
        11,
        16 << 16,
        300,
        200,
        9,
        (16 << 16) | 1,
        12,
        4,
        4,
        (8 << 16) | 6,
    ]))?;
    display.dispatch_clients(state)?;
    display.flush_clients()?;
    let configure_serial = last_event_word(&drain(&mut wire)?, 11, 0)?;
    wire.write_all(&words(&[11, (12 << 16) | 6, configure_serial]))?;

    let fd = fs::memfd_create(c"prompt-test", fs::MemfdFlags::CLOEXEC)?;
    fs::ftruncate(&fd, 300 * 200 * 4)?;
    let fds = [fd.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = net::SendAncillaryBuffer::new(&mut space);
    assert!(ancillary.push(net::SendAncillaryMessage::ScmRights(&fds)));
    let pool = words(&[10, 16 << 16, 13, 300 * 200 * 4]);
    net::sendmsg(
        &wire,
        &[IoSlice::new(&pool)],
        &mut ancillary,
        net::SendFlags::empty(),
    )?;
    wire.write_all(&words(&[
        13,
        32 << 16,
        14,
        0,
        300,
        200,
        1200,
        0,
        4,
        (20 << 16) | 1,
        14,
        0,
        0,
        4,
        (8 << 16) | 6,
        12,
        (8 << 16) | 3,
    ]))?;
    display.dispatch_clients(state)?;
    assert!(state.secure.is_active());
    Ok(wire)
}

#[test]
fn secure_prompt_pointer_and_touch_moves_suppress_cursor_updates() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let mut wire = active_prompt_client(&mut display, &mut state)?;

    state.motion((640.0, 400.0).into(), 10);
    state.button(0x110, ButtonState::Pressed, 11);
    let serial = state
        .seat
        .get_pointer()
        .expect("test pointer")
        .with_grab(|serial, _| serial)
        .expect("prompt click grab");
    display.flush_clients()?;
    drain(&mut wire)?;

    wire.write_all(&words(&[12, (12 << 16) | 5, serial.into()]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.secure.is_moving());
    display.flush_clients()?;
    assert!(event_headers(&drain(&mut wire)?)?.contains(&(6, 1)));

    state.motion((740.0, 460.0).into(), 12);
    state.relative_motion(&RelativeMotionEvent {
        delta: (100.0, 60.0).into(),
        delta_unaccel: (100.0, 60.0).into(),
        utime: 12_000,
    });
    assert_eq!(state.secure.offset(), (100, 60).into());
    display.flush_clients()?;
    let during = event_headers(&drain(&mut wire)?)?;
    assert!(
        !during.iter().any(|&(obj, _)| obj == 6 || obj == 7),
        "no pointer or touch events during prompt pointer move: {during:?}"
    );

    state.button(0x110, ButtonState::Released, 13);
    assert!(!state.secure.is_moving());
    assert!(!state.seat.get_pointer().unwrap().is_grabbed());
    display.flush_clients()?;
    let end_events = event_headers(&drain(&mut wire)?)?;
    assert!(end_events.contains(&(6, 0)), "re-enters on release");
    assert!(!end_events.contains(&(6, 3)), "no stray button release");

    state.touch_down(TouchSlot::from(Some(0)), (740.0, 460.0).into(), 20);
    state.touch_frame();
    display.flush_clients()?;
    let touch_serial = last_event_word(&drain(&mut wire)?, 7, 0)?;
    wire.write_all(&words(&[12, (12 << 16) | 5, touch_serial]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.secure.is_dragging());
    display.flush_clients()?;
    let touch_start = event_headers(&drain(&mut wire)?)?;
    assert!(
        touch_start.contains(&(7, 1)),
        "touch prompt move lifts touch"
    );
    assert!(
        touch_start.contains(&(6, 1)),
        "touch prompt move clears pointer"
    );

    state.touch_motion(TouchSlot::from(Some(0)), (680.0, 420.0).into(), 21);
    state.motion((700.0, 440.0).into(), 22);
    assert_eq!(state.secure.offset(), (40, 20).into());
    display.flush_clients()?;
    let touch_during = event_headers(&drain(&mut wire)?)?;
    assert!(
        !touch_during.iter().any(|&(obj, _)| obj == 6 || obj == 7),
        "no pointer or touch events during touch prompt move: {touch_during:?}"
    );
    state.touch_up(TouchSlot::from(Some(0)), 23);
    assert!(!state.secure.is_dragging());
    Ok(())
}
