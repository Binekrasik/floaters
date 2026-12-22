use super::*;
use crate::{
    input::{
        actions::Action,
        devices::{is_open_tablet_driver, layout_bounds},
        geometry::distance,
        interaction::{InteractionSource, tiling_action},
    },
    state::State,
};
use floaters_core::{Placement, Rect, ResizeEdge, Snap};
use smithay::{
    backend::input::{ButtonState, KeyState},
    input::keyboard::FilterResult,
    reexports::{calloop::EventLoop, wayland_server::Display},
    utils::SERIAL_COUNTER,
};

#[test]
fn a_pointer_button_cancels_a_super_tap_and_consumed_releases_stop_here() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    state.super_tap = Some(smithay::backend::input::Keycode::new(133));
    state.button(0x110, ButtonState::Pressed, 0);
    assert_eq!(state.super_tap, None);
    state.consumed_buttons.insert(0x110);
    state.button(0x110, ButtonState::Released, 1);
    assert!(state.consumed_buttons.is_empty());
    Ok(())
}

#[test]
fn tablets_span_the_bounding_box_of_every_output() {
    let left = Rect::new(0, 0, 2560, 1440).unwrap();
    let right = Rect::new(2560, 0, 1920, 1080).unwrap();
    assert_eq!(
        layout_bounds([left, right]),
        Some(Rect::new(0, 0, 4480, 1440).unwrap())
    );
    let above = Rect::new(-200, -1080, 1920, 1080).unwrap();
    assert_eq!(
        layout_bounds([left, above]),
        Some(Rect::new(-200, -1080, 2760, 2520).unwrap())
    );
    assert_eq!(layout_bounds([left]), Some(left));
    assert_eq!(layout_bounds([]), None);
}

#[test]
fn open_tablet_driver_devices_are_recognised_by_name() {
    assert!(is_open_tablet_driver(
        "OpenTabletDriver Virtual Artist Tablet"
    ));
    assert!(is_open_tablet_driver("OpenTabletDriver Virtual Tablet"));
    assert!(!is_open_tablet_driver("Wacom Intuos S Pen"));
}

#[test]
fn tiling_activation_uses_output_edges_with_priority_for_corners() {
    let area = Rect::new(-1280, -100, 1280, 800).unwrap();
    for (point, expected) in [
        ((-1279.0, 200.0), Some(Action::Snap(Snap::Left))),
        ((-1.0, 200.0), Some(Action::Snap(Snap::Right))),
        ((-1279.0, -99.0), Some(Action::Snap(Snap::TopLeft))),
        ((-1.0, -99.0), Some(Action::Snap(Snap::TopRight))),
        ((-1279.0, 699.0), Some(Action::Snap(Snap::BottomLeft))),
        ((-1.0, 699.0), Some(Action::Snap(Snap::BottomRight))),
        ((-640.0, -99.0), Some(Action::Maximize)),
        ((-640.0, 699.0), None),
        ((-1268.0, -88.0), None),
        ((-13.0, 200.0), None),
    ] {
        assert_eq!(tiling_action(area, point.into()), expected, "{point:?}");
    }
}

#[test]
fn portrait_side_edges_snap_to_the_pointer_half() {
    let area = Rect::new(1920, 0, 1080, 1872).unwrap();
    for (point, expected) in [
        ((1921.0, 400.0), Some(Action::Snap(Snap::Left))),
        ((2999.0, 935.0), Some(Action::Snap(Snap::Left))),
        ((1921.0, 936.0), Some(Action::Snap(Snap::Right))),
        ((2999.0, 1500.0), Some(Action::Snap(Snap::Right))),
        ((1921.0, 1.0), Some(Action::Snap(Snap::TopLeft))),
        ((2999.0, 1871.0), Some(Action::Snap(Snap::BottomRight))),
        ((2400.0, 1.0), Some(Action::Maximize)),
    ] {
        assert_eq!(tiling_action(area, point.into()), expected, "{point:?}");
    }
}

#[test]
fn tiling_preview_clears_on_release_cancellation_and_placement_changes() -> anyhow::Result<()> {
    use floaters_core::{OutputId, WorkspaceId};

    for interruption in ["release", "cancel", "minimize", "maximize"] {
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let area = Rect::new(0, 0, 1280, 800)?;
        let geometry = Rect::new(-200, 300, 440, 260)?;
        let output = OutputId(1);
        state.policy.add_output(output, area)?;
        let id = state
            .policy
            .create_window(output, WorkspaceId(0), geometry)?;
        state.interaction = Some(Interaction {
            id,
            geometry,
            pointer: (2.0, 320.0).into(),
            placement: Placement::Floating,
            edge: None,
            source: InteractionSource::Compositor { button: 0x110 },
            moved: true,
        });
        state.animations.tiling_preview = Some(crate::animation::TilingPreview::new(
            id,
            output,
            geometry.into(),
            Snap::Left.geometry(area),
            std::time::Instant::now(),
            crate::config::schema::Animations::default(),
        ));
        match interruption {
            "release" => state.button(0x110, ButtonState::Released, 1),
            "cancel" => state.cancel_pointer_input(),
            "minimize" => state.apply_action(Action::Minimize, Some(id)),
            "maximize" => state.apply_action(Action::Maximize, Some(id)),
            _ => unreachable!("test interruptions"),
        }
        assert!(state.animations.tiling_preview.is_none(), "{interruption}");
        assert!(state.interaction.is_none(), "{interruption}");
    }
    Ok(())
}

#[test]
fn ctrl_alt_function_keys_resolve_through_the_active_xkb_keymap() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let keyboard = state.seat.get_keyboard().expect("test keyboard");
    for code in [29u32, 56] {
        state.keyboard_input((code + 8).into(), KeyState::Pressed, 0);
    }
    for (code, vt) in (59u32..=68).chain([87, 88]).zip(1u8..=12) {
        let action = keyboard.input(
            &mut state,
            (code + 8).into(),
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            0,
            |_, modifiers, key| {
                FilterResult::Intercept(crate::input::actions::shortcut(
                    modifiers,
                    key.modified_sym().raw(),
                ))
            },
        );
        assert_eq!(action, Some(Some(Action::SwitchVt(vt))));
        state.keyboard_input((code + 8).into(), KeyState::Released, 0);
    }
    Ok(())
}

#[test]
fn caps_lock_turns_on_and_off_on_press() -> anyhow::Result<()> {
    const CAPS: u32 = 58 + 8;
    let event_loop = EventLoop::<State>::try_new()?;
    let display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let keyboard = state.seat.get_keyboard().expect("test keyboard");
    let caps = || {
        let on = keyboard.modifier_state().caps_lock;
        assert_eq!(keyboard.led_state().caps, Some(on), "the LED follows");
        on
    };
    for _ in 0..2 {
        state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
        assert!(caps(), "on when pressed");
        state.keyboard_input(CAPS.into(), KeyState::Released, 0);
        assert!(caps(), "still on when released");
        state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
        assert!(!caps(), "off when pressed again");
        // Typing before the key comes back up is lowercase.
        state.keyboard_input((30u32 + 8).into(), KeyState::Pressed, 0);
        assert!(!caps());
        state.keyboard_input((30u32 + 8).into(), KeyState::Released, 0);
        state.keyboard_input(CAPS.into(), KeyState::Released, 0);
        assert!(!caps(), "still off when released");
        assert!(keyboard.pressed_keys().is_empty());
    }

    // Losing input while the key is down must not swallow a later release.
    state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
    state.keyboard_input(CAPS.into(), KeyState::Released, 0);
    state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
    state.release_keyboard_input();
    state.keyboard_input(CAPS.into(), KeyState::Pressed, 0);
    state.keyboard_input(CAPS.into(), KeyState::Released, 0);
    assert!(caps() && keyboard.pressed_keys().is_empty());
    Ok(())
}

#[test]
fn session_pause_clears_held_keys_and_nested_mode_forwards_vt_shortcuts() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let keyboard = state.seat.get_keyboard().expect("test keyboard");
    for code in [29u32, 56, 62] {
        state.keyboard_input((code + 8).into(), KeyState::Pressed, 0);
    }
    assert!(
        state.shortcut_keys.is_empty(),
        "nested Ctrl+Alt+F4 must be forwarded"
    );
    assert_eq!(keyboard.pressed_keys().len(), 3);
    assert!(keyboard.modifier_state().ctrl && keyboard.modifier_state().alt);
    assert!(state.running);
    state.shortcut_keys.insert((62u32 + 8).into());
    state.release_keyboard_input();
    assert!(keyboard.pressed_keys().is_empty());
    assert!(!keyboard.modifier_state().ctrl && !keyboard.modifier_state().alt);
    assert!(state.shortcut_keys.is_empty());
    assert!(state.running);
    state.keyboard_input((30u32 + 8).into(), KeyState::Pressed, 0);
    assert_eq!(keyboard.pressed_keys().len(), 1);
    assert!(
        state.shortcut_keys.is_empty(),
        "ordinary typing must resume"
    );
    Ok(())
}

#[test]
fn restoring_a_drag_preserves_the_horizontal_anchor_and_title_offset() {
    let maximized = Rect::new(100, 200, 1200, 800).unwrap();
    let floating = Rect::new(300, 400, 600, 300).unwrap();
    assert_eq!(
        restored_drag_geometry(maximized, floating, (1000.0, 224.0).into()),
        Some(Rect::new(550, 200, 600, 300).unwrap())
    );
    let snapped = Rect::new(-1200, -800, 600, 800).unwrap();
    assert_eq!(
        restored_drag_geometry(snapped, floating, (-1050.0, -780.0).into()),
        Some(Rect::new(-1200, -800, 600, 300).unwrap())
    );
}

#[test]
fn resize_keeps_opposite_edges_and_stops_at_one_pixel() {
    let rect = Rect::new(10, 20, 100, 80).unwrap();
    assert_eq!(
        interaction_geometry(rect, 30, 40, Some(ResizeEdge::TopLeft)),
        Some(Rect::new(40, 60, 70, 40).unwrap())
    );
    assert_eq!(
        interaction_geometry(rect, 500, 500, Some(ResizeEdge::TopLeft)),
        Some(Rect::new(109, 99, 1, 1).unwrap())
    );
    assert_eq!(
        interaction_geometry(rect, -500, -500, Some(ResizeEdge::BottomRight)),
        Some(Rect::new(10, 20, 1, 1).unwrap())
    );
}
#[test]
fn input_numbers_must_be_finite_and_fit_signed_coordinates() {
    assert_eq!(rounded_i32(1.6), Some(2));
    assert_eq!(rounded_i32(f64::from(i32::MIN)), Some(i32::MIN));
    assert_eq!(rounded_i32(f64::from(i32::MAX)), Some(i32::MAX));
    for value in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::from(i32::MAX) + 1.0,
    ] {
        assert_eq!(rounded_i32(value), None);
    }
}
#[test]
fn output_distance_selects_nearest_monitor_across_gaps() {
    let left = Rect::new(-100, 0, 100, 100).unwrap();
    let right = Rect::new(100, 0, 100, 100).unwrap();
    let point = (80.0, 50.0).into();
    assert!(distance(point, right) < distance(point, left));
    assert_eq!(distance((-50.0, 50.0).into(), left), 0.0);
}
#[test]
fn overflowing_move_is_rejected() {
    assert!(interaction_geometry(Rect::new(i32::MAX - 1, 0, 1, 1).unwrap(), 10, 0, None).is_none());
}
