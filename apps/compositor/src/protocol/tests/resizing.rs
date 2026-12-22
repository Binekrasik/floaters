//! Title-bar moves, border ownership and client resize requests share the compositor's seat handlers.
use super::*;
use smithay::{
    backend::input::ButtonState,
    input::pointer::{CursorIcon, MotionEvent},
    reexports::rustix::{self, fs, net},
};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd};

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
            snapshot: crate::animations::Snapshot::default(),
            probe: crate::responsiveness::Probe::default(),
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

#[test]
fn maximizing_configures_the_final_layout_without_stretching_a_delayed_client() -> anyhow::Result<()>
{
    for decorated in [false, true] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (_wire, surface, id) = window_client(&mut display, &mut state, decorated)?;
        state.policy.maximize(id)?;
        state.configure_windows();
        let window = state.policy.window(id).unwrap();
        let managed = &state.windows[&id];
        let title = crate::scene::title_height(&managed.surface, window.placement());
        let WindowSurface::Wayland(toplevel) = &managed.surface else {
            unreachable!("test Wayland client")
        };
        assert_eq!(
            toplevel.with_pending_state(|pending| pending.size),
            Some((1280, 800 - title).into())
        );
        state.animations.finish();
        state.pointer_location = (40.0, 60.0).into();
        assert_eq!(
            state.pointer_motion_focus(),
            Some((surface, (-20.0, f64::from(title - 20)).into()))
        );
        state.pointer_location = (1000.0, 700.0).into();
        assert!(state.pointer_motion_focus().is_none());
    }
    Ok(())
}

#[test]
fn restoring_maximized_keeps_delayed_client_input_native_and_clipped() -> anyhow::Result<()> {
    for decorated in [false, true] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface, id) = window_client(&mut display, &mut state, decorated)?;
        let output = floaters_core::OutputId(1);
        state
            .policy
            .add_output(output, Rect::new(0, 0, 180, 160)?)?;
        let title = crate::scene::title_height(
            &state.windows[&id].surface,
            floaters_core::Placement::Floating,
        );
        let floating = Rect::new(30, 30, 80, u32::try_from(80 + title)?)?;
        state.policy.move_resize(id, output, floating)?;
        state.configure_windows();
        state.animations.finish();
        state.policy.maximize(id)?;
        state.configure_windows();
        state.animations.finish();
        state.policy.restore(id)?;
        // Future sampling pins the first animation frame while real pointer dispatch uses Instant::now().
        state.animations.sync(
            &state.policy,
            &mut state.windows,
            &HashMap::new(),
            &[],
            Instant::now() + std::time::Duration::from_secs(1),
        );
        state.configure_windows();
        let WindowSurface::Wayland(toplevel) = &state.windows[&id].surface else {
            unreachable!("test Wayland client")
        };
        toplevel.with_pending_state(|pending| {
            assert_eq!(pending.size, Some((80, 80).into()));
            assert!(!pending.states.contains(xdg_toplevel::State::Maximized));
        });
        assert_eq!(state.policy.window(id).unwrap().geometry(), floating);
        state.pointer_location = (40.0, f64::from(title + 40)).into();
        assert_eq!(
            state.pointer_motion_focus(),
            Some((surface.clone(), (-20.0, f64::from(title - 20)).into()))
        );
        for point in [(190.0, f64::from(title + 40)), (40.0, 190.0)] {
            state.pointer_location = point.into();
            assert!(
                state.pointer_motion_focus().is_none(),
                "clipped client content cannot receive input"
            );
        }
        let serial = pending_serial(&state, id);
        commit_geometry(
            &mut display,
            &mut state,
            &mut wire,
            serial,
            [20, 20, 80, 80],
        )?;
        state.pointer_location = (40.0, f64::from(title + 40)).into();
        assert_eq!(
            state.pointer_motion_focus(),
            Some((surface.clone(), (-20.0, f64::from(title - 20)).into()))
        );
        state.animations.finish();
        state.pointer_location = (70.0, f64::from(title + 70)).into();
        assert_eq!(
            state.pointer_motion_focus(),
            Some((surface, (10.0, f64::from(title + 10)).into()))
        );
    }
    Ok(())
}

#[test]
fn restored_content_waits_for_the_client_layout_after_the_animation_finishes() -> anyhow::Result<()>
{
    for decorated in [false, true] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface, id) = window_client(&mut display, &mut state, decorated)?;
        let title = crate::scene::title_height(
            &state.windows[&id].surface,
            floaters_core::Placement::Floating,
        );
        let rect = Rect::new(30, 30, 80, u32::try_from(80 + title)?)?;
        state
            .policy
            .move_resize(id, floaters_core::OutputId(1), rect)?;
        state.configure_windows();
        state.animations.finish();
        state.policy.maximize(id)?;
        state.configure_windows();
        state.animations.finish();
        state.policy.restore(id)?;
        state.configure_windows();
        state.animations.finish();
        let viewport = |state: &State| {
            crate::scene::window_content_viewport(
                &state.animations,
                &state.windows[&id],
                state.policy.window(id).unwrap(),
                Instant::now(),
            )
        };
        assert_eq!(viewport(&state), Some(rect));
        state.pointer_location = (70.0, f64::from(title + 70)).into();
        assert_eq!(
            state.pointer_motion_focus(),
            Some((surface.clone(), (10.0, f64::from(title + 10)).into()))
        );
        state.pointer_location = (160.0, f64::from(title + 70)).into();
        assert!(state.pointer_motion_focus().is_none());
        let serial = pending_serial(&state, id);
        commit_geometry(
            &mut display,
            &mut state,
            &mut wire,
            serial,
            [20, 20, 80, 80],
        )?;
        assert_eq!(viewport(&state), None);
        state.pointer_location = (70.0, f64::from(title + 70)).into();
        assert_eq!(
            state.pointer_motion_focus(),
            Some((surface, (10.0, f64::from(title + 10)).into()))
        );
    }
    Ok(())
}

#[test]
fn floating_clients_resize_themselves_without_moving_the_visible_origin() -> anyhow::Result<()> {
    for decorated in [false, true] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, _, id) = window_client(&mut display, &mut state, decorated)?;
        for (x, y, geometry) in [
            (100, 100, [30, 40, 190, 150]),
            (100, 100, [10, 5, 220, 200]),
            (-80, -70, [30, 40, 190, 150]),
            (1200, 740, [10, 5, 220, 200]),
        ] {
            let window = state.policy.window(id).expect("test window");
            state.policy.move_resize(
                id,
                window.output(),
                Rect::new(x, y, window.geometry().width(), window.geometry().height())?,
            )?;
            let serial = pending_serial(&state, id);
            commit_geometry(&mut display, &mut state, &mut wire, serial, geometry)?;
            let window = state.policy.window(id).expect("test policy window");
            let managed = state.windows.get(&id).expect("test managed window");
            let title = u32::try_from(crate::scene::title_height(
                &managed.surface,
                window.placement(),
            ))?;
            assert_eq!(
                window.geometry(),
                Rect::new(x, y, geometry[2], geometry[3] + title)?
            );
            assert_eq!(
                crate::scene::content_origin(managed, window.geometry(), window.placement()),
                (
                    x - i32::try_from(geometry[0])?,
                    y + i32::try_from(title)? - i32::try_from(geometry[1])?,
                )
                    .into()
            );
            let WindowSurface::Wayland(surface) = &managed.surface else {
                unreachable!("test Wayland client")
            };
            assert_eq!(
                surface.with_pending_state(|pending| pending.size),
                Some((i32::try_from(geometry[2])?, i32::try_from(geometry[3])?).into())
            );
        }
    }
    Ok(())
}

#[test]
fn pending_resizes_keep_input_native_and_clip_old_content() -> anyhow::Result<()> {
    for decorated in [false, true] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface, id) = window_client(&mut display, &mut state, decorated)?;
        let title = crate::scene::title_height(
            &state.windows[&id].surface,
            floaters_core::Placement::Floating,
        );
        for (width, height) in [(320, 300), (190, 100), (320, 100), (190, 300)] {
            let rect = Rect::new(80, 90, width, height + u32::try_from(title)?)?;
            state
                .policy
                .move_resize(id, floaters_core::OutputId(1), rect)?;
            state.configure_windows();
            state.animations.finish();
            assert!(!crate::scene::content_size_matches(
                &state.windows[&id],
                rect,
                floaters_core::Placement::Floating,
            ));
            state.pointer_location = (130.0, f64::from(140 + title)).into();
            assert_eq!(
                state.pointer_motion_focus(),
                Some((surface.clone(), (60.0, f64::from(70 + title)).into())),
                "pending resize preserves the client's geometry offset and input scale"
            );
            for (x, y) in [
                (80 + width.min(200) + 5, 140),
                (130, 90 + height.min(200) + 5),
            ] {
                state.pointer_location = (f64::from(x), f64::from(y) + f64::from(title)).into();
                assert!(
                    state.pointer_motion_focus().is_none(),
                    "cropped pixels and edge copies cannot receive client input"
                );
            }
        }
        let serial = pending_serial(&state, id);
        commit_geometry(
            &mut display,
            &mut state,
            &mut wire,
            serial,
            [20, 20, 190, 220],
        )?;
        let rect = state.policy.window(id).expect("test window").geometry();
        assert!(crate::scene::content_size_matches(
            &state.windows[&id],
            rect,
            floaters_core::Placement::Floating,
        ));
        state.pointer_location = (210.0, f64::from(140 + title)).into();
        assert_eq!(
            state.pointer_motion_focus(),
            Some((surface, (60.0, f64::from(70 + title)).into())),
            "client decoration margins become available again after the redraw"
        );
    }
    Ok(())
}

#[test]
fn delayed_client_commits_cannot_undo_a_resize_after_button_release() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    let initial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        initial,
        [20, 20, 200, 200],
    )?;
    hover(&mut state, 101.0, 101.0);
    state.button(0x110, ButtonState::Pressed, 2);
    let serial = state
        .seat
        .get_pointer()
        .expect("test pointer")
        .with_grab(|serial, _| serial)
        .expect("client press grab");
    wire.write_all(&words(&[10, (20 << 16) | 6, 6, serial.into(), 5]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.interaction.is_some());
    let resizing = pending_serial(&state, id);
    let requested = Rect::new(80, 90, 220, 210)?;
    state
        .policy
        .resize(id, requested, floaters_core::ResizeEdge::TopLeft)?;
    state.configure_window(id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        resizing,
        [20, 20, 200, 200],
    )?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        requested
    );
    state.button(0x110, ButtonState::Released, 3);
    assert!(state.interaction.is_none());
    let final_configure = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        None,
        [20, 20, 200, 200],
    )?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        requested
    );
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        final_configure,
        [20, 20, 200, 200],
    )?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        requested,
        "acking the final configure does not make an unchanged old buffer a client resize"
    );
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        None,
        [20, 20, 220, 210],
    )?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        requested
    );
    let next = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        next,
        [20, 20, 190, 150],
    )?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(80, 90, 190, 150)?
    );
    Ok(())
}

#[test]
fn client_size_changes_preserve_maximized_snapped_and_fullscreen_placement() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    for placement in [
        floaters_core::Placement::Maximized,
        floaters_core::Placement::Snapped(floaters_core::Snap::Left),
        floaters_core::Placement::Fullscreen,
    ] {
        match placement {
            floaters_core::Placement::Maximized => state.policy.maximize(id)?,
            floaters_core::Placement::Snapped(snap) => state.policy.snap(id, snap)?,
            floaters_core::Placement::Fullscreen => state.policy.set_fullscreen(id, true)?,
            floaters_core::Placement::Floating => unreachable!("test constrained placements"),
        }
        state.configure_window(id);
        let expected = state.policy.window(id).expect("test window").geometry();
        let serial = pending_serial(&state, id);
        commit_geometry(
            &mut display,
            &mut state,
            &mut wire,
            serial,
            [20, 20, 190, 150],
        )?;
        let window = state.policy.window(id).expect("test window");
        assert_eq!(window.geometry(), expected);
        assert_eq!(window.placement(), placement);
    }
    Ok(())
}

#[test]
fn server_borders_own_all_eight_resize_cursors_and_keep_them_through_release() -> anyhow::Result<()>
{
    use CursorIcon::{EResize, NResize, NeResize, NwResize, SResize, SeResize, SwResize, WResize};
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _, id) = window_client(&mut display, &mut state, true)?;
    let pointer = state.seat.get_pointer().expect("test pointer");
    for (x, y, icon) in [
        (101.0, 101.0, NwResize),
        (200.0, 101.0, NResize),
        (299.0, 101.0, NeResize),
        (101.0, 200.0, WResize),
        (299.0, 200.0, EResize),
        (101.0, 299.0, SwResize),
        (200.0, 299.0, SResize),
        (299.0, 299.0, SeResize),
    ] {
        hover(&mut state, x, y);
        assert_eq!(state.cursor, CursorImageStatus::Named(icon));
        assert!(
            pointer.current_focus().is_none(),
            "server borders must not hover clients"
        );
        state.cursor_image(&state.seat.clone(), CursorImageStatus::Hidden);
        assert_eq!(
            state.cursor,
            CursorImageStatus::Named(icon),
            "client cursor updates cannot override borders"
        );
        state.button(0x110, ButtonState::Pressed, 2);
        assert!(
            state.interaction.is_some(),
            "every indicated border starts resizing"
        );
        hover(&mut state, 600.0, 500.0);
        assert_eq!(state.cursor, CursorImageStatus::Named(icon));
        state.button(0x110, ButtonState::Released, 3);
        state.update_pointer_cursor();
        assert!(state.interaction.is_none());
        assert_eq!(state.cursor, CursorImageStatus::default_named());
    }
    hover(&mut state, 299.0, 200.0);
    state.policy.maximize(id)?;
    state.configure_windows();
    assert!(
        state.cursor_override.is_none(),
        "maximized content keeps its client cursor"
    );
    state.policy.restore(id)?;
    state.configure_windows();
    state.animations.finish();
    hover(&mut state, 299.0, 200.0);
    state.button(0x110, ButtonState::Pressed, 2);
    assert!(state.interaction.is_some());
    state.policy.minimize(id)?;
    state.configure_windows();
    assert!(
        state.interaction.is_none(),
        "hiding a resizing window releases its cursor"
    );
    assert_eq!(
        state.cursor,
        CursorImageStatus::default_named(),
        "hiding a window refreshes stationary hover"
    );
    Ok(())
}

#[test]
fn client_decorations_keep_input_and_cursor_control_outside_window_geometry() -> anyhow::Result<()>
{
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, _) = window_client(&mut display, &mut state, false)?;
    let pointer = state.seat.get_pointer().expect("test pointer");
    for (x, y) in [
        (98.0, 180.0),
        (301.0, 180.0),
        (180.0, 98.0),
        (180.0, 301.0),
        (101.0, 101.0),
    ] {
        hover(&mut state, x, y);
        assert_eq!(pointer.current_focus(), Some(surface.clone()));
        state.cursor_image(
            &state.seat.clone(),
            CursorImageStatus::Named(CursorIcon::Text),
        );
        assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Text));
        state.button(0x110, ButtonState::Pressed, 2);
        assert!(
            state.interaction.is_none(),
            "client decides whether a border starts a resize"
        );
        let serial = pointer
            .with_grab(|serial, _| serial)
            .expect("client press grab");
        wire.write_all(&words(&[10, (20 << 16) | 6, 6, serial.into(), 10]))?;
        display.dispatch_clients(&mut state)?;
        state.update_pointer_cursor();
        assert!(
            state.interaction.is_some(),
            "authorized client resize must work in shadow margins"
        );
        assert!(
            pointer.current_focus().is_none(),
            "starting a resize leaves the client surface"
        );
        assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::SeResize));
        state.button(0x110, ButtonState::Released, 3);
        assert!(state.interaction.is_none());
        assert!(!pointer.is_grabbed());
        assert_eq!(pointer.current_focus(), Some(surface.clone()));
        state.update_pointer_cursor();
        assert!(state.cursor_override.is_none());
        state.cursor_image(
            &state.seat.clone(),
            CursorImageStatus::Named(CursorIcon::Text),
        );
        assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Text));
    }
    Ok(())
}

#[test]
fn a_client_button_grab_keeps_its_cursor_when_crossing_a_server_border() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, surface, _) = window_client(&mut display, &mut state, true)?;
    hover(&mut state, 180.0, 180.0);
    state.cursor_image(
        &state.seat.clone(),
        CursorImageStatus::Named(CursorIcon::Crosshair),
    );
    state.button(0x110, ButtonState::Pressed, 2);
    hover(&mut state, 299.0, 200.0);
    assert_eq!(
        state
            .seat
            .get_pointer()
            .expect("test pointer")
            .current_focus(),
        Some(surface)
    );
    assert_eq!(
        state.cursor,
        CursorImageStatus::Named(CursorIcon::Crosshair)
    );
    state.button(0x110, ButtonState::Released, 3);
    state.update_pointer_cursor();
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::EResize));
    Ok(())
}

#[test]
fn interrupted_pointer_input_releases_client_grabs_and_resizing_state() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    let pointer = state.seat.get_pointer().expect("test pointer");
    hover(&mut state, 301.0, 180.0);
    state.button(0x110, ButtonState::Pressed, 2);
    state.button(0x111, ButtonState::Pressed, 3);
    let serial = pointer.with_grab(|serial, _| serial).expect("client grab");
    wire.write_all(&words(&[10, (20 << 16) | 6, 6, serial.into(), 8]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.interaction.is_some());

    state.cancel_pointer_input();
    assert!(state.interaction.is_none());
    assert!(
        !pointer.is_grabbed(),
        "focus loss must cancel the client grab"
    );
    let surface = state
        .windows
        .get(&id)
        .expect("test window")
        .surface
        .wl_surface();
    let resizing = compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .expect("test toplevel")
            .lock()
            .expect("test toplevel lock")
            .pending_configures()
            .last()
            .expect("cancel configure")
            .state
            .states
            .contains(xdg_toplevel::State::Resizing)
    });
    assert!(
        !resizing,
        "focus loss must clear the client's resizing state"
    );
    hover(&mut state, 180.0, 180.0);
    state.button(0x110, ButtonState::Pressed, 4);
    state.button(0x110, ButtonState::Released, 5);
    assert!(
        !pointer.is_grabbed(),
        "a missed secondary release must not pin the next click grab"
    );
    Ok(())
}

#[test]
fn hiding_a_clicked_window_releases_pointer_focus_and_border_control() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, surface, id) = window_client(&mut display, &mut state, true)?;
    let pointer = state.seat.get_pointer().expect("test pointer");
    hover(&mut state, 180.0, 180.0);
    state.button(0x110, ButtonState::Pressed, 2);
    state.policy.minimize(id)?;
    state.configure_windows();
    assert!(
        !pointer.is_grabbed(),
        "hidden windows cannot keep a click grab"
    );
    assert_ne!(pointer.current_focus(), Some(surface));
    state.policy.focus(id)?;
    state.configure_windows();
    state.animations.finish();
    hover(&mut state, 299.0, 200.0);
    assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::EResize));
    state.button(0x110, ButtonState::Pressed, 3);
    assert!(state.interaction.is_some());
    state.button(0x110, ButtonState::Released, 4);
    Ok(())
}

#[test]
fn maximizing_during_a_resize_stops_the_drag() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _, id) = window_client(&mut display, &mut state, true)?;
    hover(&mut state, 299.0, 200.0);
    state.button(0x110, ButtonState::Pressed, 2);
    assert!(state.interaction.is_some());
    state.apply_action(crate::actions::Action::Maximize, Some(id));
    assert!(
        state.interaction.is_none(),
        "placement changes must end the resize"
    );
    let geometry = state.policy.window(id).expect("test window").geometry();
    state.motion((250.0, 200.0).into(), 3);
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        geometry
    );
    assert_eq!(
        state.policy.window(id).expect("test window").placement(),
        floaters_core::Placement::Maximized
    );
    state.button(0x110, ButtonState::Released, 4);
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

#[test]
fn title_bar_double_clicks_toggle_maximization() -> anyhow::Result<()> {
    use floaters_core::{Placement, Snap};

    for placement in [
        Placement::Floating,
        Placement::Maximized,
        Placement::Snapped(Snap::Left),
    ] {
        for first_press in [10, u32::MAX - 100] {
            let event_loop = EventLoop::<State>::try_new()?;
            let mut display = Display::<State>::new()?;
            let mut state = State::new(display.handle(), "test", event_loop.handle())?;
            let (_wire, _, id) = window_client(&mut display, &mut state, true)?;
            let floating = state.policy.window(id).expect("test window").geometry();
            match placement {
                Placement::Maximized => state.policy.maximize(id)?,
                Placement::Snapped(snap) => state.policy.snap(id, snap)?,
                Placement::Floating => {}
                Placement::Fullscreen => unreachable!("test placements"),
            }
            state.configure_windows();
            state.animations.finish();
            let geometry = state.policy.window(id).expect("test window").geometry();
            hover(
                &mut state,
                f64::from(geometry.x() + 40),
                f64::from(geometry.y() + 16),
            );
            state.button(0x110, ButtonState::Pressed, first_press);
            state.button(0x110, ButtonState::Released, first_press.wrapping_add(20));
            assert_eq!(
                state.policy.window(id).expect("test window").placement(),
                placement
            );
            state.button(0x110, ButtonState::Pressed, first_press.wrapping_add(150));
            let expected = if placement == Placement::Maximized {
                Placement::Floating
            } else {
                Placement::Maximized
            };
            assert_eq!(
                state.policy.window(id).expect("test window").placement(),
                expected
            );
            assert!(
                state.interaction.is_none(),
                "double-click cannot leave a drag"
            );
            assert!(
                state.title_bar_click.is_none(),
                "the click pair is consumed"
            );
            state.button(0x110, ButtonState::Released, first_press.wrapping_add(170));
            assert!(!state.seat.get_pointer().expect("test pointer").is_grabbed());
            assert!(state.pointer_buttons.is_empty());
            if expected == Placement::Floating {
                assert_eq!(
                    state.policy.window(id).expect("test window").geometry(),
                    floating
                );
            }
        }
    }
    Ok(())
}

#[test]
fn title_bar_double_clicks_require_nearby_uninterrupted_clicks() -> anyhow::Result<()> {
    for interruption in [
        "timeout",
        "distance",
        "other button",
        "client click",
        "cancel",
    ] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (_wire, _, id) = window_client(&mut display, &mut state, true)?;
        hover(&mut state, 140.0, 116.0);
        state.button(0x110, ButtonState::Pressed, 100);
        state.button(0x110, ButtonState::Released, 120);
        let mut next_press = 250;
        match interruption {
            "timeout" => next_press = 501,
            "distance" => {
                hover(&mut state, 148.0, 116.0);
            }
            "other button" => {
                state.button(0x111, ButtonState::Pressed, 150);
                state.button(0x111, ButtonState::Released, 170);
            }
            "client click" => {
                hover(&mut state, 180.0, 200.0);
                state.button(0x110, ButtonState::Pressed, 150);
                state.button(0x110, ButtonState::Released, 170);
                hover(&mut state, 140.0, 116.0);
            }
            "cancel" => state.cancel_pointer_input(),
            _ => unreachable!("test interruptions"),
        }
        state.button(0x110, ButtonState::Pressed, next_press);
        state.button(0x110, ButtonState::Released, next_press + 20);
        assert_eq!(
            state.policy.window(id).expect("test window").placement(),
            floaters_core::Placement::Floating,
            "{interruption} must prevent a double-click"
        );
    }
    Ok(())
}

#[test]
fn snapped_windows_are_tiled_on_every_edge() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _, id) = window_client(&mut display, &mut state, false)?;
    let edges = [
        xdg_toplevel::State::TiledLeft,
        xdg_toplevel::State::TiledRight,
        xdg_toplevel::State::TiledTop,
        xdg_toplevel::State::TiledBottom,
    ];
    let tiled = |state: &State| {
        let WindowSurface::Wayland(toplevel) = &state.windows[&id].surface else {
            unreachable!("test Wayland client")
        };
        toplevel.with_pending_state(|pending| edges.map(|edge| pending.states.contains(edge)))
    };
    for snap in [floaters_core::Snap::Left, floaters_core::Snap::BottomRight] {
        state.policy.snap(id, snap)?;
        state.configure_windows();
        assert_eq!(tiled(&state), [true; 4], "{snap:?}");
    }
    state.policy.maximize(id)?;
    state.configure_windows();
    assert_eq!(
        tiled(&state),
        [false; 4],
        "maximized windows say so instead"
    );
    state.policy.restore(id)?;
    state.configure_windows();
    assert_eq!(tiled(&state), [false; 4], "floating");
    Ok(())
}

#[test]
fn constrained_title_bar_clicks_preserve_placement() -> anyhow::Result<()> {
    for decorated in [false, true] {
        for placement in [
            floaters_core::Placement::Maximized,
            floaters_core::Placement::Snapped(floaters_core::Snap::Left),
        ] {
            let event_loop = EventLoop::<State>::try_new()?;
            let mut display = Display::<State>::new()?;
            let mut state = State::new(display.handle(), "test", event_loop.handle())?;
            let (mut wire, _, id) = window_client(&mut display, &mut state, decorated)?;
            if placement == floaters_core::Placement::Maximized {
                state.policy.maximize(id)?;
            } else {
                state.policy.snap(id, floaters_core::Snap::Left)?;
            }
            state.configure_windows();
            state.animations.finish();
            let geometry = state.policy.window(id).expect("test window").geometry();
            hover(&mut state, 160.0, 8.0);
            state.button(0x110, ButtonState::Pressed, 2);
            if !decorated {
                request_client_move(&mut display, &mut state, &mut wire)?;
            }
            state.configure_windows();
            assert!(state.interaction.is_some(), "a pending move remains valid");
            let window = state.policy.window(id).expect("test window");
            assert_eq!(window.placement(), placement);
            assert_eq!(window.geometry(), geometry);
            state.button(0x110, ButtonState::Released, 5);
            assert!(state.interaction.is_none());
            let window = state.policy.window(id).expect("test window");
            assert_eq!(
                window.placement(),
                placement,
                "a click cannot trigger snapping"
            );
            assert_eq!(window.geometry(), geometry);
            assert!(!state.seat.get_pointer().expect("test pointer").is_grabbed());
        }
    }
    Ok(())
}

#[test]
fn pending_title_bar_drags_cancel_on_hide_or_placement_change() -> anyhow::Result<()> {
    for decorated in [false, true] {
        for action in [
            crate::actions::Action::Minimize,
            crate::actions::Action::Fullscreen,
        ] {
            let event_loop = EventLoop::<State>::try_new()?;
            let mut display = Display::<State>::new()?;
            let mut state = State::new(display.handle(), "test", event_loop.handle())?;
            let (mut wire, _, id) = window_client(&mut display, &mut state, decorated)?;
            state.policy.maximize(id)?;
            state.configure_windows();
            state.animations.finish();
            hover(&mut state, 160.0, 16.0);
            state.button(0x110, ButtonState::Pressed, 2);
            if !decorated {
                request_client_move(&mut display, &mut state, &mut wire)?;
            }
            assert!(state.interaction.is_some());
            state.apply_action(action, Some(id));
            assert!(state.interaction.is_none());
            assert!(!state.seat.get_pointer().expect("test pointer").is_grabbed());
            let window = state.policy.window(id).expect("test window");
            let placement = window.placement();
            let geometry = window.geometry();
            hover(&mut state, 220.0, 76.0);
            state.button(0x110, ButtonState::Released, 4);
            let window = state.policy.window(id).expect("test window");
            assert_eq!(window.placement(), placement);
            assert_eq!(window.geometry(), geometry);
        }
    }
    Ok(())
}

#[test]
fn unmapping_or_closing_a_window_cannot_leave_a_grab_on_its_live_surface() -> anyhow::Result<()> {
    for close in [false, true] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface, id) = window_client(&mut display, &mut state, false)?;
        let pointer = state.seat.get_pointer().expect("test pointer");
        hover(&mut state, 180.0, 180.0);
        state.button(0x110, ButtonState::Pressed, 2);
        if close {
            wire.write_all(&words(&[10, 8 << 16]))?;
        } else {
            wire.write_all(&words(&[4, (20 << 16) | 1, 0, 0, 0, 4, (8 << 16) | 6]))?;
        }
        display.dispatch_clients(&mut state)?;
        assert!(
            surface.is_alive(),
            "the wl_surface itself has not been destroyed"
        );
        assert!(state.policy.window(id).is_none());
        assert!(
            !pointer.is_grabbed(),
            "a live unmapped surface must not retain a grab"
        );
        assert_ne!(pointer.current_focus(), Some(surface));
        let (_next_wire, _, _) = window_client(&mut display, &mut state, true)?;
        hover(&mut state, 299.0, 200.0);
        assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::EResize));
        state.button(0x110, ButtonState::Pressed, 3);
        assert!(state.interaction.is_some());
        state.button(0x110, ButtonState::Released, 4);
    }
    Ok(())
}

#[test]
fn interrupted_popup_grabs_dismiss_the_popup_and_release_both_input_devices() -> anyhow::Result<()>
{
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, _) = window_client(&mut display, &mut state, false)?;
    let pointer = state.seat.get_pointer().expect("test pointer");
    hover(&mut state, 180.0, 180.0);
    state.button(0x110, ButtonState::Pressed, 2);
    let serial = pointer.with_grab(|serial, _| serial).expect("client grab");
    wire.write_all(&words(&[
        8,
        (12 << 16) | 1,
        14,
        14,
        (16 << 16) | 1,
        30,
        30,
        14,
        (24 << 16) | 2,
        0,
        0,
        30,
        30,
        3,
        12 << 16,
        15,
        8,
        (16 << 16) | 2,
        16,
        15,
        16,
        (20 << 16) | 2,
        17,
        9,
        14,
        17,
        (16 << 16) | 1,
        6,
        serial.into(),
    ]))?;
    display.dispatch_clients(&mut state)?;
    assert!(state.popup_grab.is_some());
    assert!(
        state
            .seat
            .get_keyboard()
            .expect("test keyboard")
            .is_grabbed()
    );
    display.flush_clients()?;
    drain(&mut wire)?;
    state.cancel_pointer_input();
    assert!(!pointer.is_grabbed());
    assert!(
        !state
            .seat
            .get_keyboard()
            .expect("test keyboard")
            .is_grabbed()
    );
    assert!(state.popup_grab.is_none());
    display.flush_clients()?;
    assert!(
        drain(&mut wire)?
            .windows(8)
            .any(|event| event == words(&[17, (8 << 16) | 1])),
        "the client must receive popup_done"
    );
    Ok(())
}

#[test]
fn reusing_a_client_cursor_surface_updates_its_hotspot_without_a_commit() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, _) = window_client(&mut display, &mut state, false)?;
    let serial = hover(&mut state, 180.0, 180.0);
    wire.write_all(&words(&[
        3,
        12 << 16,
        14,
        14,
        (20 << 16) | 1,
        13,
        0,
        0,
        7,
        24 << 16,
        serial.into(),
        14,
        3,
        5,
        14,
        (8 << 16) | 6,
    ]))?;
    display.dispatch_clients(&mut state)?;
    assert!(matches!(state.cursor, CursorImageStatus::Surface(_)));
    assert_eq!(
        state.cursor_bounds.expect("cursor bounds").loc,
        (177, 175).into()
    );
    wire.write_all(&words(&[7, 24 << 16, serial.into(), 14, 9, 11]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        state.cursor_bounds.expect("updated cursor bounds").loc,
        (171, 169).into()
    );
    wire.write_all(&words(&[14, 8 << 16]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(state.cursor, CursorImageStatus::default_named());
    Ok(())
}

#[test]
fn frames_for_a_superseded_configure_keep_the_newest_floating_size() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    let serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        serial,
        [0, 0, 190, 150],
    )?;
    let output = state.policy.window(id).expect("test window").output();
    // A 220x200 configure the client never draws is replaced by one back to 190x150, such as a
    // snap followed at once by a restore.
    state
        .policy
        .move_resize(id, output, Rect::new(100, 100, 220, 200)?)?;
    state.configure_window(id);
    let restored = Rect::new(100, 100, 190, 150)?;
    state.policy.move_resize(id, output, restored)?;
    state.configure_window(id);
    // The client acknowledges the newest configure, then its rendering thread commits the frame
    // it drew for the superseded one.
    let serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        serial,
        [0, 0, 220, 200],
    )?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        restored
    );
    // Once the client draws the newest size, a size it picks itself is adopted again.
    commit_geometry(&mut display, &mut state, &mut wire, None, [0, 0, 190, 150])?;
    commit_geometry(&mut display, &mut state, &mut wire, None, [0, 0, 220, 200])?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(100, 100, 220, 200)?
    );
    Ok(())
}

#[test]
fn unsettled_floating_commit_does_not_suppress_sync_once_configure_settles() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    state.policy.maximize(id)?;
    state.configure_windows();
    let max_serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        max_serial,
        [0, 0, 1280, 800],
    )?;

    // Restore sends configure S1; an activation change before the client responds queues S2.
    state.policy.restore(id)?;
    state.configure_windows();
    let restore_serial = pending_serial(&state, id);
    let WindowSurface::Wayland(toplevel) = &state.windows[&id].surface else {
        unreachable!("xdg toplevel");
    };
    toplevel.with_pending_state(|pending| pending.states.unset(xdg_toplevel::State::Activated));
    let second_serial = toplevel.send_pending_configure();
    assert!(second_serial.is_some());

    // Client commits a new floating size against S1 while S2 is still pending.
    let before = state.policy.window(id).expect("test window").geometry();
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        restore_serial,
        [20, 20, 420, 310],
    )?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        before,
        "unsettled commits wait for all pending configures"
    );

    // Once the client acknowledges S2 (even without changing geometry again), policy catches up.
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        second_serial,
        [20, 20, 420, 310],
    )?;
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(before.x(), before.y(), 420, 310)?
    );
    Ok(())
}

#[test]
fn client_self_resize_during_move_drag_updates_window_and_drag_geometry() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, false)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let initial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        initial,
        [0, 0, 200, 200],
    )?;
    state.policy.maximize(id)?;
    state.configure_windows();
    state.animations.finish();
    let max_serial = pending_serial(&state, id);
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        max_serial,
        [0, 0, 1280, 800],
    )?;

    // Start a client move drag and drag past the restore threshold while keeping the button held.
    hover(&mut state, 100.0, 20.0);
    state.button(0x110, ButtonState::Pressed, 2);
    request_client_move(&mut display, &mut state, &mut wire)?;
    assert!(state.interaction.is_some());
    state.motion((120.0, 20.0).into(), 3);
    assert_eq!(
        state.policy.window(id).expect("test window").placement(),
        floaters_core::Placement::Floating
    );
    let restore_serial = pending_serial(&state, id);

    // Mid-drag, client commits a slightly different floating size than configured (e.g. CSD delta).
    commit_geometry(
        &mut display,
        &mut state,
        &mut wire,
        restore_serial,
        [20, 20, 252, 240],
    )?;
    let mid_drag = state.policy.window(id).expect("test window").geometry();
    assert_eq!((mid_drag.width(), mid_drag.height()), (252, 240));

    // Further motion during the same drag keeps the client-committed size instead of reverting.
    state.motion((160.0, 40.0).into(), 4);
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(mid_drag.x() + 40, mid_drag.y() + 20, 252, 240)?
    );
    state.button(0x110, ButtonState::Released, 5);
    assert!(state.interaction.is_none());
    assert_eq!(
        state.policy.window(id).expect("test window").geometry(),
        Rect::new(mid_drag.x() + 40, mid_drag.y() + 20, 252, 240)?
    );
    Ok(())
}

#[test]
fn dragging_a_window_mid_animation_keeps_its_own_size() -> anyhow::Result<()> {
    use smithay::backend::input::TouchSlot;
    let settled = Rect::new(100, 100, 200, 200)?;
    let grabbed = (150.0, 120.0);
    for (opening, touch) in [(true, false), (true, true), (false, false), (false, true)] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (_wire, _, id) = window_client(&mut display, &mut state, true)?;
        state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
        if opening {
            state.animations = crate::animations::Animations::default();
        } else {
            state.policy.maximize(id)?;
            state.sync_animations();
            state.animations.finish();
            state.policy.restore(id)?;
        }
        state.sync_animations();
        let shown = state
            .animations
            .rect(id, settled, std::time::Instant::now())
            .rounded_rect()
            .expect("shown geometry");
        assert!(
            shown.width().abs_diff(200) > 5,
            "the window should still be changing size: {shown:?}"
        );

        let slot = TouchSlot::from(Some(1));
        if touch {
            state.touch_down(slot, grabbed.into(), 1);
            state.touch_motion(slot, (190.0, 150.0).into(), 2);
        } else {
            hover(&mut state, grabbed.0, grabbed.1);
            assert!(state.start_pointer_interaction(id, None));
            state.motion((190.0, 150.0).into(), 2);
        }
        let dragged = state.policy.window(id).expect("test window").geometry();
        assert_eq!(
            (dragged.width(), dragged.height()),
            (200, 200),
            "opening {opening}, touch {touch}"
        );
        assert!(
            dragged.contains(190.0, 150.0),
            "the pointer left the window it drags: {dragged:?}"
        );
    }
    Ok(())
}
