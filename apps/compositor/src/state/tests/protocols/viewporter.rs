//! Wire requests verify viewport commits, renderer geometry, input bounds and client errors.
use crate::state::tests::*;
use smithay::{
    backend::renderer::utils::{SurfaceView, with_renderer_surface_state},
    desktop::{WindowSurfaceType, utils::under_from_surface_tree},
    reexports::rustix::{self, fs, net},
    utils::Rectangle,
};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd};

fn viewport_client(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<(UnixStream, WlSurface)> {
    let (mut wire, surface, globals) = client_surface(display, state)?;
    bind_global(&mut wire, &globals, "wl_shm", 1, 6)?;
    display.dispatch_clients(state)?;

    let fd = fs::memfd_create(c"viewport-test", fs::MemfdFlags::CLOEXEC)?;
    fs::ftruncate(&fd, 200 * 100 * 4)?;
    let fds = [fd.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = net::SendAncillaryBuffer::new(&mut space);
    assert!(ancillary.push(net::SendAncillaryMessage::ScmRights(&fds)));
    let pool = words(&[6, 16 << 16, 7, 200 * 100 * 4]);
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
        7,
        32 << 16,
        8,
        0,
        200,
        100,
        800,
        0,
        4,
        (20 << 16) | 1,
        8,
        0,
        0,
        4,
        (12 << 16) | 8,
        2,
        4,
        (8 << 16) | 6,
    ]))?;
    bind_global(&mut wire, &globals, "wp_viewporter", 1, 9)?;
    wire.write_all(&words(&[9, (16 << 16) | 1, 10, 4]))?;
    display.dispatch_clients(state)?;
    display.flush_clients()?;
    drain(&mut wire)?;
    Ok((wire, surface))
}

fn view(surface: &WlSurface) -> SurfaceView {
    with_renderer_surface_state(surface, |state| state.view())
        .flatten()
        .expect("test surface has a buffer")
}

#[test]
fn viewport_commits_crop_and_scale_rendering_and_input_bounds() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = viewport_client(&mut display, &mut state)?;
    let original = view(&surface);
    assert_eq!(original.dst, (100, 50).into());

    wire.write_all(&words(&[
        10,
        (24 << 16) | 1,
        10 * 256 + 128,
        5 * 256 + 64,
        40 * 256 + 128,
        20 * 256 + 128,
        10,
        (16 << 16) | 2,
        160,
        120,
    ]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(view(&surface), original, "viewport state waits for commit");
    wire.write_all(&words(&[4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        view(&surface).src,
        Rectangle::new((10.5, 5.25).into(), (40.5, 20.5).into())
    );
    assert_eq!(view(&surface).dst, (160, 120).into());
    assert_eq!(
        crate::scene::surface_geometry(&surface).size,
        (160, 120).into()
    );
    for (point, inside) in [((159.5, 119.5), true), ((160.0, 60.0), false)] {
        let hit = under_from_surface_tree(&surface, point.into(), (0, 0), WindowSurfaceType::ALL);
        assert_eq!(hit.is_some(), inside);
        if let Some((target, origin)) = hit {
            assert_eq!(target, surface);
            assert_eq!(origin, (0, 0).into(), "input uses surface coordinates");
        }
    }

    wire.write_all(&words(&[
        10,
        (24 << 16) | 1,
        10 * 256,
        5 * 256,
        40 * 256,
        20 * 256,
        10,
        (16 << 16) | 2,
        u32::MAX,
        u32::MAX,
        4,
        (8 << 16) | 6,
    ]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(view(&surface).dst, (40, 20).into(), "crop without scaling");

    let cropped = view(&surface);
    wire.write_all(&words(&[10, 8 << 16]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        view(&surface),
        cropped,
        "viewport destruction waits for commit"
    );
    wire.write_all(&words(&[4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(view(&surface), original);
    Ok(())
}

#[test]
fn invalid_viewports_report_protocol_errors_without_stalling_other_clients() -> anyhow::Result<()> {
    for (request, error) in [
        (words(&[10, (16 << 16) | 2, 0, 10]), 0),
        (
            words(&[10, (24 << 16) | 1, 0, 0, 384, 256, 4, (8 << 16) | 6]),
            1,
        ),
        (
            words(&[
                10,
                (24 << 16) | 1,
                90 * 256,
                0,
                20 * 256,
                10 * 256,
                4,
                (8 << 16) | 6,
            ]),
            2,
        ),
    ] {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut invalid, _) = viewport_client(&mut display, &mut state)?;
        let (mut ready, surface) = viewport_client(&mut display, &mut state)?;
        invalid.write_all(&request)?;
        ready.write_all(&words(&[10, (16 << 16) | 2, 50, 25, 4, (8 << 16) | 6]))?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        assert_eq!(view(&surface).dst, (50, 25).into());
        let events = drain(&mut invalid)?;
        assert!(
            events.windows(8).any(|event| event == words(&[10, error])),
            "invalid viewport must report error {error}; events: {events:?}"
        );
    }
    Ok(())
}
