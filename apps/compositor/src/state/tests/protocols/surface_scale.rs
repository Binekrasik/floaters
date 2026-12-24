//! A surface enters its output again when the output's scale changes.
use crate::{
    config::schema::Scale,
    protocols::surface_scale::{Target, send},
    state::tests::*,
};
use smithay::output::{Output, PhysicalProperties, Subpixel};

#[test]
fn a_window_that_moves_has_its_outputs_compared_again() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (_wire, _surface, id) = window_client(&mut display, &mut state, false)?;
    let other = floaters_core::OutputId(2);
    state
        .policy
        .add_output(other, Rect::new(1280, 0, 1280, 800)?)?;
    state.configure_windows();
    state.sync_surface_outputs();
    assert!(!state.surface_outputs_dirty);
    // Asserts in itself that nothing was missed.
    state.sync_surface_outputs();
    state
        .policy
        .move_resize(id, other, Rect::new(1400, 100, 200, 200)?)?;
    state.configure_windows();
    assert!(state.surface_outputs_dirty);
    state.sync_surface_outputs();
    state.sync_surface_outputs();
    Ok(())
}

#[test]
fn a_scale_change_sends_leave_and_enter_for_that_output_only() -> anyhow::Result<()> {
    const ENTER: u32 = 0;
    const LEAVE: u32 = 1;
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, globals) = client_surface(&mut display, &mut state)?;
    let outputs = [1, 2].map(|id| {
        let output = Output::new(
            format!("test-{id}"),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
            },
        );
        let area = Rect::new(0, 0, 100, 100).expect("valid area");
        (floaters_core::OutputId(id), area, output)
    });
    // Only the first output is bound, so each event on the surface is about that output.
    let _global = outputs[0].2.create_global::<State>(&display.handle());
    drop(globals);
    let (id, other) = (outputs[0].0, outputs[1].0);
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let advertised = drain(&mut wire)?;
    let name = advertised
        .windows(24)
        .find(|event| &event[16..] == b"wl_outpu")
        .map(|event| u32::from_ne_bytes(event[8..12].try_into().expect("four bytes")))
        .expect("advertised output");
    let globals = Globals::from([(b"wl_output".to_vec(), name)]);
    bind_global(&mut wire, &globals, "wl_output", 4, 6)?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    drain(&mut wire)?;

    let scaled = Scale::try_from(1.2).expect("valid scale");
    let target = |own: Scale, second: Scale| Target {
        shown: vec![(id, own), (other, second)],
        scale: own,
    };
    let mut told = None;
    for (next, expected) in [
        (target(scaled, Scale::ONE), vec![ENTER]),
        (target(scaled, Scale::ONE), vec![]),
        (target(scaled, scaled), vec![]),
        (target(Scale::ONE, scaled), vec![LEAVE, ENTER]),
        (target(scaled, scaled), vec![LEAVE, ENTER]),
        (
            Target {
                shown: vec![(other, scaled)],
                scale: scaled,
            },
            vec![LEAVE],
        ),
    ] {
        send(&surface, told.as_ref(), &next, &outputs);
        told = Some(next);
        display.flush_clients()?;
        let events = drain(&mut wire)?;
        let mut remaining = events.as_slice();
        let mut received = Vec::new();
        while remaining.len() >= 8 {
            let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
            let opcode = header & 0xffff;
            if remaining[..4] == 4u32.to_ne_bytes() && opcode <= LEAVE {
                received.push(opcode);
            }
            remaining = &remaining[usize::try_from(header >> 16)?..];
        }
        assert_eq!(received, expected);
    }
    Ok(())
}
