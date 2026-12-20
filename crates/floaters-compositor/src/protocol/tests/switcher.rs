//! Real seat input keeps Alt+Tab modal, restores instantly and cancels on focus interruption.
use super::{resizing::window_client, *};
use smithay::backend::input::KeyState;

fn key(state: &mut State, code: u32, pressed: bool) {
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

fn tab(state: &mut State) {
    key(state, 15, true);
    key(state, 15, false);
}

#[test]
fn switcher_cycles_without_focusing_and_accepts_on_alt_release() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, false)?;
    let (_c, _, third) = window_client(&mut display, &mut state, true)?;
    key(&mut state, 56, true);
    tab(&mut state);
    assert!(state.switcher.is_open());
    assert_eq!(state.policy.focused(), Some(third));
    assert!(state.seat.get_keyboard().unwrap().current_focus().is_none());
    tab(&mut state);
    assert_eq!(state.policy.focused(), Some(third));
    key(&mut state, 56, false);
    assert!(!state.switcher.is_open());
    assert_eq!(state.policy.focused(), Some(first));
    assert!(state.seat.get_keyboard().unwrap().current_focus().is_some());

    state.focus(third);
    key(&mut state, 56, true);
    key(&mut state, 42, true);
    tab(&mut state);
    key(&mut state, 42, false);
    key(&mut state, 56, false);
    assert_eq!(state.policy.focused(), Some(second));
    Ok(())
}

#[test]
fn switcher_includes_minimized_windows_and_restores_without_a_transition() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, true)?;
    state.policy.minimize(first)?;
    state.configure_windows();
    state.animations.finish();
    key(&mut state, 56, true);
    tab(&mut state);
    assert!(state.policy.window(first).unwrap().minimized());
    assert_eq!(state.policy.focused(), Some(second));
    key(&mut state, 56, false);
    assert_eq!(state.policy.focused(), Some(first));
    assert!(!state.policy.window(first).unwrap().minimized());
    let rect = state.policy.window(first).unwrap().geometry();
    assert_eq!(
        state.animations.rect(first, rect, Instant::now()),
        rect.into()
    );
    assert!(!state.animations.tick(Instant::now()));
    assert!(state.animation_timer.is_none());
    Ok(())
}

#[test]
fn switcher_escape_and_keyboard_focus_loss_cancel_selection() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, _) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, true)?;
    for interrupted in [false, true] {
        key(&mut state, 56, true);
        tab(&mut state);
        if interrupted {
            state.release_keyboard_input();
        } else {
            key(&mut state, 1, true);
            key(&mut state, 1, false);
            key(&mut state, 56, false);
        }
        assert!(!state.switcher.is_open());
        assert_eq!(state.policy.focused(), Some(second));
    }
    Ok(())
}

#[test]
fn switcher_publishes_output_local_cards_and_close_hover_for_the_shell() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, true)?;
    assert!(
        state
            .switcher
            .snapshot(&state.policy, &state.windows)
            .is_none(),
        "no session means nothing for the shell to draw"
    );
    key(&mut state, 56, true);
    tab(&mut state);
    let model = state
        .switcher
        .snapshot(&state.policy, &state.windows)
        .expect("open session is published");
    let (first_id, second_id) = (
        state.windows[&first].external_id,
        state.windows[&second].external_id,
    );
    assert_eq!(model.selected, first_id);
    assert_eq!(model.close_hover, None);
    assert_eq!(
        model
            .cards
            .iter()
            .map(|card| card.window)
            .collect::<Vec<_>>(),
        [second_id, first_id]
    );
    let area = state
        .policy
        .output_bounds(state.switcher.output().expect("open session"))
        .expect("session output exists");
    let [panel_x, panel_y, panel_w, panel_h] = model.panel;
    assert!(panel_x + panel_w <= area.width() && panel_y + panel_h <= area.height());
    let card = model
        .cards
        .iter()
        .find(|card| card.window == first_id)
        .expect("selected card is visible");
    let contains = |outer: [u32; 4], inner: [u32; 4]| {
        inner[0] >= outer[0]
            && inner[1] >= outer[1]
            && inner[0] + inner[2] <= outer[0] + outer[2]
            && inner[1] + inner[3] <= outer[1] + outer[3]
    };
    assert!(contains(model.panel, card.geometry));
    assert!(contains(card.geometry, card.close));
    assert!(contains(card.geometry, card.preview));

    state.pointer_location = (
        f64::from(area.x()) + f64::from(card.close[0]) + 1.0,
        f64::from(area.y()) + f64::from(card.close[1]) + 1.0,
    )
        .into();
    state.switcher_motion();
    let hovered = state
        .switcher
        .snapshot(&state.policy, &state.windows)
        .expect("session stays open");
    assert_eq!(hovered.close_hover, Some(first_id));
    assert_eq!(hovered.selected, first_id);
    key(&mut state, 1, true);
    key(&mut state, 1, false);
    key(&mut state, 56, false);
    assert!(
        state
            .switcher
            .snapshot(&state.policy, &state.windows)
            .is_none()
    );
    Ok(())
}

#[test]
fn switcher_publishes_the_next_session_and_chrome_identity_ignores_only_the_selection()
-> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, _first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, _second) = window_client(&mut display, &mut state, true)?;
    let (_c, _, _third) = window_client(&mut display, &mut state, true)?;
    for (external_id, window) in (100..).zip(state.windows.values_mut()) {
        window.external_id = external_id;
    }
    let forecast = state
        .switcher
        .upcoming(
            &state.policy,
            &state.windows,
            false,
            state.shortcut_output(),
        )
        .expect("windows exist");
    assert!(
        state
            .switcher
            .upcoming(&state.policy, &state.windows, true, state.shortcut_output())
            .is_none(),
        "animations move previews every frame, so no forecast is published"
    );
    key(&mut state, 56, true);
    tab(&mut state);
    let session = state
        .switcher
        .snapshot(&state.policy, &state.windows)
        .expect("open session is published");
    assert_eq!(
        session, forecast,
        "the shell can show the forecast on the first frame"
    );
    assert!(
        state
            .switcher
            .upcoming(
                &state.policy,
                &state.windows,
                false,
                state.shortcut_output()
            )
            .is_none(),
        "an open session is published instead of a forecast"
    );
    tab(&mut state);
    let moved = state
        .switcher
        .snapshot(&state.policy, &state.windows)
        .expect("open session is published");
    assert_ne!(moved.selected, session.selected);
    assert_eq!(
        moved.chrome, session.chrome,
        "selection alone keeps the chrome"
    );
    let (_d, _, _fourth) = window_client(&mut display, &mut state, true)?;
    state.refresh_switcher();
    let grown = state
        .switcher
        .snapshot(&state.policy, &state.windows)
        .expect("open session is published");
    assert_ne!(grown.chrome, moved.chrome, "a new card changes the chrome");
    key(&mut state, 56, false);
    Ok(())
}

#[test]
fn hovering_a_card_keeps_the_selection_and_clicking_it_switches() -> anyhow::Result<()> {
    use smithay::backend::input::ButtonState;
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, true)?;
    let (_c, _, third) = window_client(&mut display, &mut state, true)?;
    for (external_id, window) in (100..).zip(state.windows.values_mut()) {
        window.external_id = external_id;
    }
    for click in [false, true] {
        state.focus(third);
        key(&mut state, 56, true);
        tab(&mut state);
        let model = state
            .switcher
            .snapshot(&state.policy, &state.windows)
            .expect("open session is published");
        assert_eq!(model.selected, state.windows[&second].external_id);
        let card = model
            .cards
            .iter()
            .find(|card| card.window == state.windows[&first].external_id)
            .expect("the first window has a card");
        let area = state
            .policy
            .output_bounds(state.switcher.output().expect("open session"))
            .expect("session output exists");
        state.pointer_location = (
            f64::from(area.x()) + f64::from(card.geometry[0]) + 4.0,
            f64::from(area.y()) + f64::from(card.geometry[1]) + 4.0,
        )
            .into();
        state.switcher_motion();
        assert_eq!(
            state
                .switcher
                .snapshot(&state.policy, &state.windows)
                .expect("session stays open")
                .selected,
            model.selected,
            "hovering leaves the selection to the keyboard"
        );
        if click {
            state.switcher_button(0x110, ButtonState::Pressed);
            state.switcher_button(0x110, ButtonState::Released);
        }
        key(&mut state, 56, false);
        assert_eq!(
            state.policy.focused(),
            Some(if click { first } else { second })
        );
    }
    Ok(())
}

/// An open session over three windows. Returns the published session and a point on the card of the
/// window neither focused nor selected, with that window.
fn open_over(state: &mut State, target: WindowId) -> (floaters_ipc::Switcher, Point<f64, Logical>) {
    for (external_id, window) in (100..).zip(state.windows.values_mut()) {
        window.external_id = external_id;
    }
    key(state, 56, true);
    tab(state);
    let model = published(state);
    let external = state.windows[&target].external_id;
    assert_ne!(model.selected, external);
    let card = model
        .cards
        .iter()
        .find(|card| card.window == external)
        .expect("the window has a card");
    let area = state
        .policy
        .output_bounds(state.switcher.output().expect("open session"))
        .expect("session output exists");
    let point = (
        f64::from(area.x()) + f64::from(card.geometry[0]) + 4.0,
        f64::from(area.y()) + f64::from(card.geometry[1]) + 4.0,
    )
        .into();
    (model, point)
}

fn published(state: &State) -> floaters_ipc::Switcher {
    state
        .switcher
        .snapshot(&state.policy, &state.windows)
        .expect("session is open")
}

#[test]
fn enter_switches_when_pressed_while_alt_stays_down() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, true)?;
    key(&mut state, 56, true);
    tab(&mut state);
    assert_eq!(state.policy.focused(), Some(second));
    key(&mut state, 28, true);
    assert!(!state.switcher.is_open());
    assert_eq!(state.policy.focused(), Some(first));
    key(&mut state, 28, false);
    key(&mut state, 56, false);
    assert_eq!(state.policy.focused(), Some(first));
    Ok(())
}

#[test]
fn a_press_shows_while_it_can_still_switch_and_only_its_release_does() -> anyhow::Result<()> {
    use smithay::backend::input::ButtonState;
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, _) = window_client(&mut display, &mut state, true)?;
    let (_c, _, third) = window_client(&mut display, &mut state, true)?;
    let (_, point) = open_over(&mut state, first);
    let external = Some(state.windows[&first].external_id);

    state.pointer_location = point;
    state.switcher_motion();
    let hovered = published(&state);
    assert_eq!((hovered.hover, hovered.pressed), (external, None));
    tab(&mut state);
    assert_eq!(published(&state).hover, external, "keys leave the hover");

    state.switcher_button(0x111, ButtonState::Pressed);
    state.switcher_button(0x111, ButtonState::Released);
    assert!(state.switcher.is_open(), "only the primary button switches");

    state.switcher_button(0x110, ButtonState::Pressed);
    assert_eq!(published(&state).pressed, external);
    assert_eq!(state.policy.focused(), Some(third));
    state.pointer_location = (1.0, 1.0).into();
    state.switcher_motion();
    let left = published(&state);
    assert_eq!((left.hover, left.pressed), (None, None));
    state.switcher_button(0x110, ButtonState::Released);
    assert!(state.switcher.is_open(), "the release missed the card");

    state.pointer_location = point;
    state.switcher_button(0x110, ButtonState::Pressed);
    state.switcher_button(0x110, ButtonState::Released);
    assert!(!state.switcher.is_open());
    assert_eq!(state.policy.focused(), Some(first));
    Ok(())
}

#[test]
fn a_tap_switches_and_a_finger_that_slides_off_or_is_cancelled_does_not() -> anyhow::Result<()> {
    use smithay::backend::input::TouchSlot;
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, second) = window_client(&mut display, &mut state, true)?;
    let (_c, _, third) = window_client(&mut display, &mut state, true)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    state.pointer_location = (1.0, 1.0).into();
    let (model, point) = open_over(&mut state, first);
    let external = Some(state.windows[&first].external_id);
    let finger = TouchSlot::from(Some(0));
    let other = TouchSlot::from(Some(1));

    state.touch_down(finger, point, 1);
    let held = published(&state);
    assert_eq!((held.hover, held.pressed), (external, external));
    assert_eq!(held.selected, model.selected);
    state.touch_down(other, point, 2);
    state.touch_up(other, 3);
    assert!(state.switcher.is_open(), "a second finger does nothing");
    state.touch_motion(finger, (1.0, 1.0).into(), 4);
    assert_eq!(published(&state).pressed, None);
    state.touch_up(finger, 5);
    let lifted = published(&state);
    assert_eq!((lifted.hover, lifted.pressed), (None, None));

    state.touch_down(finger, point, 6);
    state.touch_cancel();
    let cancelled = published(&state);
    assert_eq!((cancelled.hover, cancelled.pressed), (None, None));
    assert_eq!(state.policy.focused(), Some(third));

    state.touch_down(finger, point, 7);
    assert_eq!(state.policy.focused(), Some(third));
    state.touch_up(finger, 8);
    assert!(!state.switcher.is_open());
    assert_eq!(state.policy.focused(), Some(first));

    // A finger from a closed session does not act on the next one.
    key(&mut state, 56, false);
    state.focus(second);
    state.focus(third);
    let (_, point) = open_over(&mut state, first);
    state.touch_down(finger, point, 9);
    key(&mut state, 1, true);
    key(&mut state, 1, false);
    key(&mut state, 56, false);
    let (_, point) = open_over(&mut state, first);
    state.touch_motion(finger, point, 10);
    state.touch_up(finger, 11);
    assert!(state.switcher.is_open());
    Ok(())
}

#[test]
fn a_stylus_tap_switches_and_a_stylus_out_of_range_neither_hovers_nor_clicks() -> anyhow::Result<()>
{
    use crate::stylus::{StylusAxes, synthetic_tablet, synthetic_tool};
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_a, _, first) = window_client(&mut display, &mut state, true)?;
    let (_b, _, _) = window_client(&mut display, &mut state, true)?;
    let (_c, _, third) = window_client(&mut display, &mut state, true)?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let (_, point) = open_over(&mut state, first);
    let external = Some(state.windows[&first].external_id);
    let tip = |state: &mut State, down| {
        state.stylus_tip(
            synthetic_tablet(),
            synthetic_tool(),
            point,
            down,
            StylusAxes::default(),
            1,
        );
    };

    tip(&mut state, true);
    let held = published(&state);
    assert_eq!((held.hover, held.pressed), (external, external));
    state.stylus_proximity(
        synthetic_tablet(),
        synthetic_tool(),
        point,
        false,
        StylusAxes::default(),
        2,
    );
    let away = published(&state);
    assert_eq!((away.hover, away.pressed), (None, None));
    assert_eq!(state.policy.focused(), Some(third));

    tip(&mut state, true);
    tip(&mut state, false);
    assert!(!state.switcher.is_open());
    assert_eq!(state.policy.focused(), Some(first));
    Ok(())
}
