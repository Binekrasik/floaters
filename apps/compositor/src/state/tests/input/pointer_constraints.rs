//! Real protocol requests exercise constraint activation, lifetime and relative motion delivery.
use crate::state::tests::*;
use smithay::{
    backend::input::ButtonState,
    input::pointer::{MotionEvent, RelativeMotionEvent},
    reexports::{
        rustix::{self, fs, net},
        wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
    },
    utils::SERIAL_COUNTER,
    wayland::pointer_constraints::with_pointer_constraint,
};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd};

fn pointer_client(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<(UnixStream, WlSurface)> {
    let (mut wire, surface, globals) = client_surface(display, state)?;
    bind_global(&mut wire, &globals, "wl_seat", 5, 6)?;
    wire.write_all(&words(&[6, 12 << 16, 7]))?;
    bind_global(&mut wire, &globals, "zwp_pointer_constraints_v1", 1, 8)?;
    bind_global(&mut wire, &globals, "zwp_relative_pointer_manager_v1", 1, 9)?;
    wire.write_all(&words(&[9, (16 << 16) | 1, 10, 7]))?;
    bind_global(&mut wire, &globals, "xdg_wm_base", 1, 11)?;
    wire.write_all(&words(&[11, (16 << 16) | 2, 12, 4, 12, (12 << 16) | 1, 13]))?;
    bind_global(&mut wire, &globals, "wl_shm", 1, 14)?;
    display.dispatch_clients(state)?;
    let toplevel = state.pending_windows.pop().expect("test toplevel");
    let serial = toplevel.send_configure();
    wire.write_all(&words(&[12, (12 << 16) | 4, serial.into()]))?;
    let fd = fs::memfd_create(c"pointer-test", fs::MemfdFlags::CLOEXEC)?;
    fs::ftruncate(&fd, 200 * 200 * 4)?;
    let fds = [fd.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = net::SendAncillaryBuffer::new(&mut space);
    assert!(ancillary.push(net::SendAncillaryMessage::ScmRights(&fds)));
    let pool = words(&[14, 16 << 16, 15, 200 * 200 * 4]);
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
        15,
        32 << 16,
        16,
        0,
        200,
        200,
        800,
        0,
        4,
        (20 << 16) | 1,
        16,
        0,
        0,
        4,
        (8 << 16) | 6,
        3,
        (12 << 16) | 1,
        17,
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
    // Constraint regions below are specified in the window's settled geometry.
    state.animations.finish();
    focus_pointer(state, &surface, (120.0, 120.0));
    display.flush_clients()?;
    drain(&mut wire)?;
    Ok((wire, surface))
}

fn focus_pointer(state: &mut State, surface: &WlSurface, position: (f64, f64)) {
    state.pointer_location = position.into();
    let pointer = state.seat.get_pointer().expect("test pointer");
    pointer.motion(
        state,
        Some((surface.clone(), (100.0, 100.0).into())),
        &MotionEvent {
            location: position.into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: 1,
        },
    );
    state.sync_pointer_constraint();
}

fn request_lock(wire: &mut UnixStream, lifetime: u32, region: u32) -> anyhow::Result<()> {
    wire.write_all(&words(&[8, (28 << 16) | 1, 18, 4, 7, region, lifetime]))?;
    Ok(())
}

fn active(state: &State, surface: &WlSurface) -> bool {
    with_pointer_constraint(
        surface,
        &state.seat.get_pointer().expect("test pointer"),
        |constraint| constraint.is_some_and(|constraint| constraint.is_active()),
    )
}

#[test]
fn a_lock_freezes_absolute_motion_and_preserves_raw_motion_buttons_and_axes() -> anyhow::Result<()>
{
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = pointer_client(&mut display, &mut state)?;
    request_lock(&mut wire, 2, 0)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(active(&state, &surface));
    display.flush_clients()?;
    assert!(
        drain(&mut wire)?
            .windows(8)
            .any(|event| event == words(&[18, 8 << 16]))
    );

    let utime = (1u64 << 32) + 123;
    state.relative_motion(&RelativeMotionEvent {
        delta: (12.0, 8.0).into(),
        delta_unaccel: (3.0, 2.0).into(),
        utime,
    });
    state.motion((900.0, 700.0).into(), 2);
    state.button(0x110, ButtonState::Pressed, 3);
    state.button(0x110, ButtonState::Released, 4);
    let pointer = state.seat.get_pointer().expect("test pointer");
    pointer.axis(
        &mut state,
        smithay::input::pointer::AxisFrame::new(5)
            .value(smithay::backend::input::Axis::Vertical, 15.0),
    );
    pointer.frame(&mut state);
    assert_eq!(state.pointer_location, (120.0, 120.0).into());
    assert_eq!(pointer.current_location(), state.pointer_location);
    assert_eq!(pointer.current_focus(), Some(surface));
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    assert!(
        events
            .windows(32)
            .any(|event| event
                == words(&[10, 32 << 16, 1, 123, 12 * 256, 8 * 256, 3 * 256, 2 * 256]))
    );
    assert!(
        !events
            .windows(8)
            .any(|event| event == words(&[7, (20 << 16) | 2])),
        "locked pointers must not emit absolute motion"
    );
    for (opcode, size) in [(3, 24), (4, 20)] {
        assert!(
            events
                .windows(8)
                .any(|event| event == words(&[7, (size << 16) | opcode]))
        );
    }
    Ok(())
}

#[test]
fn device_motion_reports_the_motion_before_the_position_it_leads_to() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface) = pointer_client(&mut display, &mut state)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let event = RelativeMotionEvent {
        delta: (12.0, 8.0).into(),
        delta_unaccel: (3.0, 2.0).into(),
        utime: 7,
    };
    let mut received = |state: &mut State| -> anyhow::Result<Vec<(u32, u32)>> {
        state.device_motion(&event, 2);
        display.flush_clients()?;
        Ok(crate::state::tests::fixture::events(&drain(&mut wire)?)?
            .into_iter()
            .map(|(object, opcode, _)| (object, opcode))
            .collect())
    };
    let (relative, motion, frame) = ((10, 0), (7, 2), (7, 5));
    assert_eq!(received(&mut state)?, [relative, motion, frame]);
    assert_eq!(state.pointer_location, (132.0, 128.0).into());
    Ok(())
}

#[test]
fn a_verified_lock_ends_with_the_first_motion_after_the_scene_changed() -> anyhow::Result<()> {
    type Change = fn(&mut State) -> anyhow::Result<()>;
    let changes: [(&str, Change); 5] = [
        ("nothing", |_| Ok(())),
        ("redraw", |state| {
            state.request_redraw();
            Ok(())
        }),
        ("window moved away", |state| {
            let id = state.policy.focused().expect("focused test window");
            state.policy.move_resize(
                id,
                floaters_core::OutputId(1),
                Rect::new(700, 400, 200, 200)?,
            )?;
            state.animations.finish();
            state.request_redraw();
            Ok(())
        }),
        ("keyboard focus", |state| {
            let keyboard = state.seat.get_keyboard().expect("test keyboard");
            keyboard.set_focus(state, None, SERIAL_COUNTER.next_serial());
            Ok(())
        }),
        ("screenshot", |state| {
            state.screenshot = Some(crate::overlays::screenshot::Screenshot::default());
            Ok(())
        }),
    ];
    for (index, (change, apply)) in changes.into_iter().enumerate() {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface) = pointer_client(&mut display, &mut state)?;
        state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
        request_lock(&mut wire, 2, 0)?;
        crate::runtime::dispatch_clients(&mut display, &mut state)?;
        let event = RelativeMotionEvent {
            delta: (5.0, 0.0).into(),
            delta_unaccel: (5.0, 0.0).into(),
            utime: 1,
        };
        state.device_motion(&event, 1);
        assert!(active(&state, &surface), "{change}");
        assert_eq!(state.pointer_location, (120.0, 120.0).into());
        apply(&mut state)?;
        state.device_motion(&event, 2);
        let holds = index < 2;
        assert_eq!(active(&state, &surface), holds, "{change}");
        assert_eq!(state.pointer_constraint.is_some(), holds, "{change}");
    }
    Ok(())
}

#[test]
fn lock_activation_waits_for_its_region_and_region_changes_apply_on_commit() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = pointer_client(&mut display, &mut state)?;
    wire.write_all(&words(&[17, (24 << 16) | 1, 40, 40, 40, 40]))?;
    request_lock(&mut wire, 1, 17)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(!active(&state, &surface));
    state.seat.get_pointer().expect("test pointer").motion(
        &mut state,
        None,
        &MotionEvent {
            location: (120.0, 120.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: 2,
        },
    );
    focus_pointer(&mut state, &surface, (160.0, 160.0));
    assert!(active(&state, &surface));
    wire.write_all(&words(&[
        17,
        (24 << 16) | 2,
        40,
        40,
        40,
        40,
        18,
        (12 << 16) | 2,
        17,
    ]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(active(&state, &surface), "region changes are buffered");
    wire.write_all(&words(&[4, (8 << 16) | 6]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(!active(&state, &surface));
    assert!(state.pointer_constraint.is_none());
    Ok(())
}

#[test]
fn focus_loss_releases_once_and_only_persistent_locks_reactivate() -> anyhow::Result<()> {
    for lifetime in [1, 2] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface) = pointer_client(&mut display, &mut state)?;
        request_lock(&mut wire, lifetime, 0)?;
        crate::runtime::dispatch_clients(&mut display, &mut state)?;
        display.flush_clients()?;
        drain(&mut wire)?;
        let keyboard = state.seat.get_keyboard().expect("test keyboard");
        keyboard.set_focus(&mut state, None, SERIAL_COUNTER.next_serial());
        state.sync_pointer_constraint();
        assert!(!active(&state, &surface));
        display.flush_clients()?;
        let events = drain(&mut wire)?;
        assert_eq!(
            events
                .windows(8)
                .filter(|event| *event == words(&[18, (8 << 16) | 1]))
                .count(),
            1
        );
        keyboard.set_focus(
            &mut state,
            Some(surface.clone().into()),
            SERIAL_COUNTER.next_serial(),
        );
        focus_pointer(&mut state, &surface, (120.0, 120.0));
        assert_eq!(active(&state, &surface), lifetime == 2);
    }
    Ok(())
}

#[test]
fn cursor_hints_do_not_move_an_active_lock_and_destroy_releases_capture() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = pointer_client(&mut display, &mut state)?;
    request_lock(&mut wire, 2, 0)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    wire.write_all(&words(&[
        18,
        (16 << 16) | 1,
        80 * 256,
        70 * 256,
        4,
        (8 << 16) | 6,
    ]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(state.pointer_location, (120.0, 120.0).into());
    assert!(active(&state, &surface));
    wire.write_all(&words(&[18, 8 << 16]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(state.pointer_constraint.is_none());
    assert!(!active(&state, &surface));
    assert_eq!(
        state.constrained_pointer_position((300.0, 300.0).into()),
        Some((300.0, 300.0).into())
    );
    Ok(())
}

#[test]
fn confinement_intersects_the_surface_input_region_and_client_region() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = pointer_client(&mut display, &mut state)?;
    wire.write_all(&words(&[
        17,
        (24 << 16) | 1,
        0,
        0,
        50,
        50,
        8,
        (28 << 16) | 2,
        18,
        4,
        7,
        17,
        2,
    ]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(active(&state, &surface));
    let clipped = state
        .constrained_pointer_position((1000.0, 120.0).into())
        .expect("confined position");
    assert!(clipped.x < 150.0 && clipped.x > 149.0);
    wire.write_all(&words(&[
        17,
        (24 << 16) | 2,
        30,
        0,
        20,
        50,
        4,
        (12 << 16) | 5,
        17,
        4,
        (8 << 16) | 6,
    ]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    let clipped = state
        .constrained_pointer_position((1000.0, 120.0).into())
        .expect("confined position");
    assert!(clipped.x < 130.0 && clipped.x > 129.0);
    let id = state.policy.focused().expect("focused test window");
    state.policy.move_resize(
        id,
        floaters_core::OutputId(1),
        Rect::new(100, 100, 400, 400)?,
    )?;
    state.sync_pointer_constraint();
    let clipped = state
        .constrained_pointer_position((1000.0, 120.0).into())
        .expect("native confinement during a pending resize");
    assert!(clipped.x < 130.0 && clipped.x > 129.0);
    Ok(())
}

#[test]
fn confinement_keeps_focus_and_client_cursor_at_server_resize_borders() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = pointer_client(&mut display, &mut state)?;
    let id = state.policy.focused().expect("focused test window");
    let WindowSurface::Wayland(toplevel) = &state.windows.get(&id).expect("test window").surface
    else {
        unreachable!("test Wayland client")
    };
    toplevel.with_pending_state(|pending| pending.decoration_mode = Some(Mode::ServerSide));
    let serial = toplevel.send_configure();
    state.policy.move_resize(
        id,
        floaters_core::OutputId(1),
        Rect::new(100, 100, 200, 232)?,
    )?;
    wire.write_all(&words(&[
        12,
        (12 << 16) | 4,
        serial.into(),
        4,
        (8 << 16) | 6,
    ]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    focus_pointer(&mut state, &surface, (120.0, 160.0));
    wire.write_all(&words(&[8, (28 << 16) | 2, 18, 4, 7, 0, 2]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(active(&state, &surface));
    let clipped = state
        .constrained_pointer_position((1000.0, 160.0).into())
        .expect("confined position");
    state.pointer_location = clipped;
    let focus = state.pointer_motion_focus();
    assert_eq!(
        focus.as_ref().map(|(focused, _)| focused),
        Some(&surface),
        "server borders cannot steal a confined client's pointer focus"
    );
    state.seat.get_pointer().expect("test pointer").motion(
        &mut state,
        focus,
        &MotionEvent {
            location: clipped,
            serial: SERIAL_COUNTER.next_serial(),
            time: 2,
        },
    );
    state.sync_pointer_constraint();
    state.update_pointer_cursor();
    assert!(active(&state, &surface));
    assert!(state.cursor_override.is_none());
    state.button(0x110, ButtonState::Pressed, 3);
    assert!(
        state.interaction.is_none(),
        "a confined click belongs to the client"
    );
    state.button(0x110, ButtonState::Released, 4);
    wire.write_all(&words(&[18, 8 << 16]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    state.update_pointer_cursor();
    assert!(state.pointer_constraint.is_none());
    assert_eq!(
        state.cursor_override,
        Some(smithay::input::pointer::CursorIcon::EResize)
    );
    Ok(())
}

#[test]
fn destroying_a_locked_surface_or_disconnecting_its_client_releases_the_seat() -> anyhow::Result<()>
{
    for disconnect in [false, true] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface) = pointer_client(&mut display, &mut state)?;
        request_lock(&mut wire, 2, 0)?;
        crate::runtime::dispatch_clients(&mut display, &mut state)?;
        assert!(active(&state, &surface));
        if disconnect {
            wire.shutdown(std::net::Shutdown::Both)?;
        } else {
            wire.write_all(&words(&[4, 8 << 16]))?;
        }
        crate::runtime::dispatch_clients(&mut display, &mut state)?;
        assert!(state.pointer_constraint.is_none());
    }
    Ok(())
}

#[test]
fn replacing_a_constraint_in_one_dispatch_retains_pointer_focus() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = pointer_client(&mut display, &mut state)?;
    request_lock(&mut wire, 2, 0)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(active(&state, &surface));
    display.flush_clients()?;
    drain(&mut wire)?;
    wire.write_all(&words(&[18, 8 << 16, 8, (28 << 16) | 1, 19, 4, 7, 0, 2]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(active(&state, &surface));
    assert_eq!(
        state
            .seat
            .get_pointer()
            .expect("test pointer")
            .current_focus(),
        Some(surface)
    );
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    assert!(
        !events
            .windows(8)
            .any(|event| event == words(&[7, (16 << 16) | 1])),
        "constraint replacement must not send a pointer leave"
    );
    Ok(())
}
