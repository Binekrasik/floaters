//! Decoration preferences negotiate on the wire and take effect with the client's commit.
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
use crate::state::tests::*;

fn decoration_configure(events: &[u8], expected: Mode) -> anyhow::Result<u32> {
    let mut remaining = events;
    let mut mode = None;
    let mut serial = None;
    while !remaining.is_empty() {
        let header = remaining
            .get(..8)
            .ok_or_else(|| anyhow::anyhow!("truncated test event header"))?;
        let object = u32::from_ne_bytes(header[..4].try_into()?);
        let header = u32::from_ne_bytes(header[4..].try_into()?);
        let size = usize::try_from(header >> 16)?;
        anyhow::ensure!(size >= 8, "invalid test event size");
        let event = remaining
            .get(..size)
            .ok_or_else(|| anyhow::anyhow!("truncated test event"))?;
        if header.trailing_zeros() >= 16 && size == 12 {
            let value = u32::from_ne_bytes(event[8..].try_into()?);
            if object == 10 {
                mode = Some(value);
                serial = None;
            } else if object == 7 && mode.is_some() {
                serial = Some(value);
            }
        }
        remaining = &remaining[size..];
    }
    assert_eq!(mode, Some(u32::from(expected)));
    serial.ok_or_else(|| anyhow::anyhow!("decoration configure must precede xdg_surface configure"))
}

#[test]
fn initial_configuration_waits_for_the_commit_and_includes_decoration_preferences()
-> anyhow::Result<()> {
    for preference in [None, Some(Mode::ClientSide), Some(Mode::ServerSide)] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, _, globals) = client_surface(&mut display, &mut state)?;
        bind_global(&mut wire, &globals, "xdg_wm_base", 1, 6)?;
        wire.write_all(&words(&[6, (16 << 16) | 2, 7, 4, 7, (12 << 16) | 1, 8]))?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        let configure_header = words(&[7, 12 << 16]);
        assert!(
            !drain(&mut wire)?
                .windows(8)
                .any(|event| event == configure_header),
            "creating the role must not configure a window before its initial commit"
        );
        bind_global(&mut wire, &globals, "zxdg_decoration_manager_v1", 1, 9)?;
        wire.write_all(&words(&[9, (16 << 16) | 1, 10, 8]))?;
        if let Some(mode) = preference {
            wire.write_all(&words(&[10, (12 << 16) | 1, mode.into()]))?;
        }
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        assert!(
            !drain(&mut wire)?
                .windows(8)
                .any(|event| event == configure_header),
            "decoration requests must join the initial configuration"
        );
        wire.write_all(&words(&[4, (8 << 16) | 6]))?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        let events = drain(&mut wire)?;
        assert_eq!(
            events
                .windows(8)
                .filter(|event| *event == configure_header)
                .count(),
            1,
            "the initial commit must produce exactly one configuration"
        );
        let expected = preference.unwrap_or(Mode::ServerSide);
        let serial = decoration_configure(&events, expected)?;
        let toplevel = state.pending_windows.last().expect("test toplevel").clone();
        assert_eq!(toplevel.current_state().decoration_mode, None);
        wire.write_all(&words(&[7, (12 << 16) | 4, serial, 4, (8 << 16) | 6]))?;
        display.dispatch_clients(&mut state)?;
        assert_eq!(toplevel.current_state().decoration_mode, Some(expected));
    }
    Ok(())
}

#[test]
fn decoration_preferences_and_default_follow_client_commits() -> anyhow::Result<()> {
    for initial in [None, Some(Mode::ClientSide), Some(Mode::ServerSide)] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, _, globals) = client_surface(&mut display, &mut state)?;
        bind_global(&mut wire, &globals, "xdg_wm_base", 1, 6)?;
        wire.write_all(&words(&[6, (16 << 16) | 2, 7, 4, 7, (12 << 16) | 1, 8]))?;
        bind_global(&mut wire, &globals, "zxdg_decoration_manager_v1", 1, 9)?;
        wire.write_all(&words(&[9, (16 << 16) | 1, 10, 8]))?;
        display.dispatch_clients(&mut state)?;
        let toplevel = state.pending_windows.last().expect("test toplevel").clone();

        for (step, preference) in [
            initial,
            Some(Mode::ClientSide),
            Some(Mode::ServerSide),
            Some(Mode::ClientSide),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            let previous = toplevel.current_state().decoration_mode;
            if let Some(mode) = preference {
                wire.write_all(&words(&[10, (12 << 16) | 1, mode.into()]))?;
            } else if step != 0 {
                wire.write_all(&words(&[10, (8 << 16) | 2]))?;
            }
            if step == 0 {
                wire.write_all(&words(&[4, (8 << 16) | 6]))?;
            }
            display.dispatch_clients(&mut state)?;
            assert_eq!(toplevel.current_state().decoration_mode, previous);
            display.flush_clients()?;
            let expected = preference.unwrap_or(Mode::ServerSide);
            let events = drain(&mut wire)?;
            if previous == Some(expected) {
                assert!(events.is_empty(), "unchanged preference needs no configure");
                continue;
            }
            let serial = decoration_configure(&events, expected)?;
            wire.write_all(&words(&[7, (12 << 16) | 4, serial]))?;
            display.dispatch_clients(&mut state)?;
            assert_eq!(toplevel.current_state().decoration_mode, previous);
            wire.write_all(&words(&[4, (8 << 16) | 6]))?;
            display.dispatch_clients(&mut state)?;
            assert_eq!(toplevel.current_state().decoration_mode, Some(expected));
            assert_eq!(
                crate::scene::title_height(
                    &WindowSurface::Wayland(toplevel.clone()),
                    floaters_core::Placement::Floating,
                ) > 0,
                expected == Mode::ServerSide,
                "only server decorations reserve a compositor title bar",
            );
        }
    }
    Ok(())
}
