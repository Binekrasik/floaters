//! Raw client probes exercise timeout, recovery, focus and key bookkeeping without a GPU.
use crate::state::tests::*;
use smithay::{
    backend::input::ButtonState, reexports::wayland_server::Resource, utils::SERIAL_COUNTER,
};

fn ping_serial(bytes: &[u8]) -> anyhow::Result<u32> {
    let mut events = bytes;
    while events.len() >= 8 {
        let object = u32::from_ne_bytes(events[..4].try_into()?);
        let header = u32::from_ne_bytes(events[4..8].try_into()?);
        let size = usize::try_from(header >> 16)?;
        if object == 8 && header.trailing_zeros() >= 16 && size == 12 {
            return Ok(u32::from_ne_bytes(events[8..12].try_into()?));
        }
        events = events
            .get(size..)
            .ok_or_else(|| anyhow::anyhow!("invalid test event"))?;
    }
    anyhow::bail!("missing xdg_wm_base ping")
}

#[test]
fn hung_client_prompt_waits_recovers_and_dismisses_without_forwarding_clicks() -> anyhow::Result<()>
{
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, id) = window_client(&mut display, &mut state, true)?;
    let now = Instant::now() + Duration::from_secs(5);
    state.check_responsiveness(now);
    display.flush_clients()?;
    let serial = ping_serial(&drain(&mut wire)?)?;
    state.check_responsiveness(now + Duration::from_secs(6));
    let prompt = state.recovery_prompt.as_ref().expect("hung client prompt");
    assert_eq!(
        prompt.kind,
        crate::window::responsiveness::PromptKind::Unresponsive(id)
    );
    let (x, y) = (prompt.rect.x() + 200, prompt.rect.y() + 120);
    assert!(
        state
            .seat
            .get_keyboard()
            .expect("keyboard")
            .current_focus()
            .is_none()
    );
    state.pointer_location = (f64::from(x), f64::from(y)).into();
    state.button(0x110, ButtonState::Pressed, 2);
    state.button(0x110, ButtonState::Released, 3);
    assert!(state.recovery_prompt.is_none(), "Wait dismisses the prompt");
    assert!(
        state.pointer_buttons.is_empty(),
        "modal click is not forwarded"
    );
    state.check_responsiveness(Instant::now() + Duration::from_secs(30));
    assert!(
        state.recovery_prompt.is_some(),
        "still-hung app is offered recovery again"
    );
    wire.write_all(&words(&[8, (12 << 16) | 3, serial]))?;
    display.dispatch_clients(&mut state)?;
    assert!(
        state.recovery_prompt.is_none(),
        "pong dismisses prompt immediately"
    );
    assert!(!state.windows.get(&id).expect("managed").probe.unresponsive);
    assert!(
        state
            .seat
            .get_keyboard()
            .expect("keyboard")
            .current_focus()
            .is_some()
    );
    Ok(())
}

#[test]
fn hung_client_force_quit_disconnects_only_the_selected_client() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, hung, id) = window_client(&mut display, &mut state, true)?;
    let (mut healthy_wire, healthy, healthy_id) = window_client(&mut display, &mut state, true)?;
    state.focus(id);
    let now = Instant::now() + Duration::from_secs(5);
    state.check_responsiveness(now);
    display.flush_clients()?;
    let healthy_serial = ping_serial(&drain(&mut healthy_wire)?)?;
    healthy_wire.write_all(&words(&[8, (12 << 16) | 3, healthy_serial]))?;
    display.dispatch_clients(&mut state)?;
    state.check_responsiveness(now + Duration::from_secs(6));
    let rect = state.recovery_prompt.as_ref().expect("prompt").rect;
    state.pointer_location = (f64::from(rect.x() + 350), f64::from(rect.y() + 120)).into();
    state.button(0x110, ButtonState::Pressed, 2);
    state.button(0x110, ButtonState::Released, 3);
    // The runtime's bounded dispatch also reaps disconnected clients when no requests are ready.
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert!(!hung.is_alive());
    assert!(state.policy.window(id).is_none());
    assert!(state.policy.window(healthy_id).is_some());
    assert!(healthy.is_alive());
    assert!(state.recovery_prompt.is_none());
    let _ = drain(&mut wire);
    Ok(())
}

#[test]
fn recovery_reconciles_held_keys_and_recenters_after_output_changes() -> anyhow::Result<()> {
    use smithay::backend::input::KeyState;
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, _) = window_client(&mut display, &mut state, true)?;
    wire.write_all(&words(&[6, (12 << 16) | 1, 14]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    drain(&mut wire)?;
    state.keyboard_input((17u32 + 8).into(), KeyState::Pressed, 1);
    let now = Instant::now() + Duration::from_secs(5);
    state.check_responsiveness(now);
    state.check_responsiveness(now + Duration::from_secs(6));
    assert!(state.recovery_prompt.is_some());
    state.keyboard_input((17u32 + 8).into(), KeyState::Released, 2);
    state.keyboard_input((30u32 + 8).into(), KeyState::Pressed, 3);
    state
        .policy
        .add_output(floaters_core::OutputId(1), Rect::new(500, 200, 600, 400)?)?;
    state.refresh_recovery_prompt(now + Duration::from_secs(6));
    assert_eq!(
        state.recovery_prompt.as_ref().expect("prompt").rect,
        Rect::new(580, 322, 440, 156)?
    );
    display.flush_clients()?;
    drain(&mut wire)?;
    state.recovery_wait();
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    let mut remaining = events.as_slice();
    let mut entered = false;
    while remaining.len() >= 8 {
        let object = u32::from_ne_bytes(remaining[..4].try_into()?);
        let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
        let size = usize::try_from(header >> 16)?;
        if object == 14 && u16::try_from(header & 65535)? == 1 {
            assert_eq!(
                u32::from_ne_bytes(remaining[16..20].try_into()?),
                0,
                "neither released nor modal-intercepted keys appear in enter"
            );
            entered = true;
        }
        remaining = &remaining[size..];
    }
    assert!(entered, "keyboard focus returns to client");
    state.keyboard_input((30u32 + 8).into(), KeyState::Released, 4);
    assert!(state.shortcut_keys.is_empty());
    Ok(())
}

#[test]
fn all_toplevels_of_a_hung_wayland_shell_client_offer_recovery() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _, first) = window_client(&mut display, &mut state, true)?;
    wire.write_all(&words(&[
        3,
        12 << 16,
        14,
        8,
        (16 << 16) | 2,
        15,
        14,
        15,
        (12 << 16) | 1,
        16,
    ]))?;
    display.dispatch_clients(&mut state)?;
    let toplevel = state.pending_windows.pop().expect("sibling toplevel");
    let second = state.policy.create_window(
        floaters_core::OutputId(1),
        state.policy.workspace(),
        Rect::new(400, 100, 200, 200)?,
    )?;
    state.windows.insert(
        second,
        ManagedWindow {
            id: second,
            external_id: 2,
            surface: WindowSurface::Wayland(toplevel),
            last_frame_size: None,
            decoration: Decoration::new(),
            snapshot: crate::animation::Snapshot::default(),
            settled_behind: false,
            probe: crate::window::responsiveness::Probe::default(),
            foreign_toplevel: None,
        },
    );
    let now = Instant::now() + Duration::from_secs(5);
    state.check_responsiveness(now);
    state.check_responsiveness(now + Duration::from_secs(6));
    for id in [first, second] {
        state.focus(id);
        assert!(state.windows.get(&id).expect("managed").probe.unresponsive);
        assert_eq!(
            state
                .recovery_prompt
                .as_ref()
                .expect("focused sibling prompt")
                .kind,
            crate::window::responsiveness::PromptKind::Unresponsive(id)
        );
    }
    Ok(())
}

#[test]
fn delayed_popup_grab_cannot_take_focus_from_the_recovery_prompt() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, _) = window_client(&mut display, &mut state, true)?;
    let serial = SERIAL_COUNTER.next_serial();
    state.record_input_serial(serial, Some(surface));
    let now = Instant::now() + Duration::from_secs(5);
    state.check_responsiveness(now);
    state.check_responsiveness(now + Duration::from_secs(6));
    assert!(state.recovery_prompt.is_some());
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
    let keyboard = state.seat.get_keyboard().expect("keyboard");
    assert!(state.popup_grab.is_none());
    assert!(!keyboard.is_grabbed());
    assert!(keyboard.current_focus().is_none());
    assert!(!state.seat.get_pointer().expect("pointer").is_grabbed());
    display.flush_clients()?;
    assert!(
        drain(&mut wire)?
            .windows(8)
            .any(|event| event == words(&[17, (8 << 16) | 1])),
        "delayed popup receives popup_done"
    );
    state.recovery_wait();
    assert!(keyboard.current_focus().is_some());
    assert!(!keyboard.is_grabbed());
    Ok(())
}
