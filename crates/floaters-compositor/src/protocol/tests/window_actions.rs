//! Modifier drags own button input and keep their selected cursor until the initiating button is released.
use super::{resizing::*, *};
use smithay::{
    backend::input::{ButtonState, KeyState},
    input::pointer::CursorIcon,
};

fn logo(state: &mut State, code: u32, pressed: bool) {
    state.keyboard_input(
        (code + 8).into(),
        if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        },
        1,
    );
}

#[test]
fn modifier_resize_locks_each_corner_and_ends_only_on_right_release() -> anyhow::Result<()> {
    for decorated in [false, true] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, _, id) = window_client(&mut display, &mut state, decorated)?;
        let pointer = state.seat.get_pointer().expect("test pointer");
        for (x, y, icon) in [
            (150.0, 160.0, CursorIcon::NwResize),
            (250.0, 160.0, CursorIcon::NeResize),
            (150.0, 250.0, CursorIcon::SwResize),
            (250.0, 250.0, CursorIcon::SeResize),
            (200.0, 200.0, CursorIcon::SeResize),
        ] {
            hover(&mut state, x, y);
            logo(&mut state, 125, true);
            display.flush_clients()?;
            drain(&mut wire)?;
            state.button(0x111, ButtonState::Pressed, 2);
            hover(&mut state, x, y);
            assert_eq!(state.interaction.as_ref().map(|drag| drag.id), Some(id));
            assert_eq!(state.cursor, CursorImageStatus::Named(icon));
            assert!(pointer.current_focus().is_none());
            assert!(state.pointer_buttons.is_empty());
            logo(&mut state, 125, false);
            for (other_x, other_y) in [(150.0, 160.0), (250.0, 250.0)] {
                hover(&mut state, other_x, other_y);
                state.button(0x110, ButtonState::Pressed, 3);
                state.button(0x110, ButtonState::Released, 4);
                state.button(0x112, ButtonState::Pressed, 5);
                state.button(0x112, ButtonState::Released, 6);
                assert!(state.interaction.is_some());
                state.cursor_image(&state.seat.clone(), CursorImageStatus::Hidden);
                assert_eq!(state.cursor, CursorImageStatus::Named(icon));
            }
            state.button(0x111, ButtonState::Released, 7);
            assert!(state.interaction.is_none());
            assert!(!pointer.is_grabbed());
            assert!(state.pointer_buttons.is_empty());
            display.flush_clients()?;
            let events = drain(&mut wire)?;
            let mut remaining = events.as_slice();
            while remaining.len() >= 8 {
                let object = u32::from_ne_bytes(remaining[..4].try_into()?);
                let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
                assert!(
                    object != 7 || header & 0xffff != 3,
                    "shortcut leaked a pointer button"
                );
                remaining = &remaining[usize::try_from(header >> 16)?..];
            }
            state.button(0x110, ButtonState::Pressed, 8);
            assert!(pointer.is_grabbed(), "ordinary application input resumes");
            state.button(0x110, ButtonState::Released, 9);
        }
    }
    Ok(())
}

#[test]
fn all_window_moves_use_grabbing_and_modifier_move_ignores_right_release() -> anyhow::Result<()> {
    for decorated in [false, true] {
        for code in [125, 126] {
            let event_loop = EventLoop::<State>::try_new()?;
            let mut display = Display::<State>::new()?;
            let mut state = State::new(display.handle(), "test", event_loop.handle())?;
            let (mut wire, surface, _) = window_client(&mut display, &mut state, decorated)?;
            hover(&mut state, 180.0, 180.0);
            logo(&mut state, code, true);
            state.button(0x110, ButtonState::Pressed, 2);
            assert!(state.interaction.is_some());
            assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));
            state.button(0x111, ButtonState::Pressed, 3);
            state.button(0x111, ButtonState::Released, 4);
            logo(&mut state, code, false);
            assert!(state.interaction.is_some());
            state.button(0x110, ButtonState::Released, 5);
            state.update_pointer_cursor();
            assert!(state.interaction.is_none());
            assert_ne!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));

            hover(
                &mut state,
                if decorated { 140.0 } else { 180.0 },
                if decorated { 116.0 } else { 180.0 },
            );
            state.button(0x110, ButtonState::Pressed, 500);
            if !decorated {
                let serial = state
                    .seat
                    .get_pointer()
                    .expect("test pointer")
                    .with_grab(|serial, _| serial)
                    .expect("client press grab");
                wire.write_all(&words(&[10, (16 << 16) | 5, 6, serial.into()]))?;
                display.dispatch_clients(&mut state)?;
                state.update_pointer_cursor();
            }
            assert!(state.interaction.is_some());
            assert_eq!(state.cursor, CursorImageStatus::Named(CursorIcon::Grabbing));
            state.button(0x110, ButtonState::Released, 501);
            assert!(state.interaction.is_none());
            hover(&mut state, 180.0, 180.0);
            assert_eq!(
                state
                    .seat
                    .get_pointer()
                    .expect("test pointer")
                    .current_focus(),
                Some(surface)
            );
        }
    }
    Ok(())
}

#[test]
fn modifier_resize_respects_placement_and_cancels_when_hidden() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _, id) = window_client(&mut display, &mut state, false)?;
    logo(&mut state, 125, true);
    for placement in [
        floaters_core::Placement::Maximized,
        floaters_core::Placement::Snapped(floaters_core::Snap::Left),
        floaters_core::Placement::Fullscreen,
    ] {
        match placement {
            floaters_core::Placement::Maximized => state.policy.maximize(id)?,
            floaters_core::Placement::Snapped(snap) => state.policy.snap(id, snap)?,
            floaters_core::Placement::Fullscreen => state.policy.set_fullscreen(id, true)?,
            floaters_core::Placement::Floating => unreachable!("test non-floating placement"),
        }
        state.configure_windows();
        state.animations.finish();
        hover(&mut state, 180.0, 180.0);
        state.button(0x111, ButtonState::Pressed, 2);
        assert!(state.interaction.is_none());
        assert_eq!(
            state.policy.window(id).expect("test window").placement(),
            placement
        );
        assert!(state.pointer_buttons.is_empty());
        state.button(0x111, ButtonState::Released, 3);
        state.policy.set_fullscreen(id, false)?;
        state.policy.restore(id)?;
    }
    state.configure_windows();
    state.animations.finish();
    hover(&mut state, 180.0, 180.0);
    state.button(0x111, ButtonState::Pressed, 4);
    assert!(state.interaction.is_some());
    state.policy.minimize(id)?;
    state.configure_windows();
    assert!(state.interaction.is_none());
    state.button(0x111, ButtonState::Released, 5);
    assert!(state.pointer_buttons.is_empty());
    Ok(())
}
