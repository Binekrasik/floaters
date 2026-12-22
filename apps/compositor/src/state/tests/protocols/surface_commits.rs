//! Blocked commits and frame callbacks.
use crate::state::tests::*;
use smithay::{
    reexports::wayland_server::Resource,
    wayland::{
        compositor,
        compositor::{CompositorHandler, SurfaceAttributes},
    },
};

#[test]
fn unfinished_client_commit_keeps_its_current_state_and_other_clients_progress()
-> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut busy_wire, busy, _) = client_surface(&mut display, &mut state)?;
    let (mut ready_wire, ready, _) = client_surface(&mut display, &mut state)?;
    let fence = compositor::Barrier::new(false);
    compositor::add_blocker(&busy, fence.clone());
    let commit = words(&[4, (12 << 16) | 8, 2, 4, (12 << 16) | 3, 6, 4, (8 << 16) | 6]);
    busy_wire.write_all(&commit)?;
    ready_wire.write_all(&commit)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    let committed = |surface| {
        compositor::with_states(surface, |states| {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            let attributes = attributes.current();
            (attributes.buffer_scale, attributes.frame_callbacks.len())
        })
    };
    assert_eq!(
        committed(&busy),
        (1, 1),
        "retain the application's ready state"
    );
    assert_eq!(
        committed(&ready),
        (2, 2),
        "another client must still commit"
    );
    assert!(!fence.is_signaled());

    fence.signal();
    let client = busy.client().expect("test client is connected");
    state
        .client_compositor_state(&client)
        .blocker_cleared(&mut state, &display.handle());
    assert_eq!(
        committed(&busy),
        (2, 2),
        "apply the waiting commit once it is ready"
    );
    Ok(())
}

#[test]
fn pointer_surface_callbacks_follow_visibility_and_nested_has_no_presentation_global()
-> anyhow::Result<()> {
    for role in [
        smithay::wayland::seat::CURSOR_IMAGE_ROLE,
        smithay::wayland::selection::data_device::DND_ICON_ROLE,
    ] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, surface, _) = client_surface(&mut display, &mut state)?;
        compositor::give_role(&surface, role).unwrap();
        let output = smithay::output::Output::new(
            "test".into(),
            smithay::output::PhysicalProperties {
                size: (0, 0).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
            },
        );
        let mut states = RenderElementStates::default();
        crate::scene::update_surface_outputs(std::slice::from_ref(&surface), &output, &states);
        smithay::desktop::utils::send_frames_surface_tree(
            &surface,
            &output,
            Duration::from_millis(1),
            None,
            smithay::desktop::utils::surface_primary_scanout_output,
        );
        let pending = || {
            compositor::with_states(&surface, |data| {
                data.cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .frame_callbacks
                    .len()
            })
        };
        assert_eq!(pending(), 1);
        states.states.insert(
            (&surface).into(),
            RenderElementState {
                visible_area: 64,
                presentation_state: RenderElementPresentationState::ZeroCopy,
            },
        );
        crate::scene::update_surface_outputs(std::slice::from_ref(&surface), &output, &states);
        smithay::desktop::utils::send_frames_surface_tree(
            &surface,
            &output,
            Duration::from_millis(2),
            None,
            smithay::desktop::utils::surface_primary_scanout_output,
        );
        assert_eq!(pending(), 0);
        assert!(smithay::desktop::utils::surface_presentation_feedback_flags_from_states(&surface, &states).contains(smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind::ZeroCopy));
        display.flush_clients()?;
        let callbacks = drain(&mut wire)?;
        assert!(
            callbacks
                .windows(12)
                .any(|event| event == words(&[5, 12 << 16, 2]))
        );
        let other = smithay::output::Output::new("other".into(), output.physical_properties());
        states
            .states
            .get_mut(&(&surface).into())
            .unwrap()
            .visible_area = 32;
        crate::scene::update_surface_outputs(std::slice::from_ref(&surface), &other, &states);
        assert_eq!(
            compositor::with_states(&surface, |states| {
                smithay::desktop::utils::surface_primary_scanout_output(&surface, states)
            }),
            Some(output)
        );
    }
    Ok(())
}
