//! Raw Wayland transactions for buffer-bound Alt+Tab metadata and the frames built from it.
use crate::{
    overlays::switcher::{
        chrome::{CommittedContent, Decision, ShrunkCard},
        content::committed,
    },
    state::tests::*,
};
use rustix::{fs, net};
use smithay::{
    backend::input::{ButtonState, KeyState},
    reexports::wayland_server::Resource,
    utils::Logical,
    wayland::{compositor, compositor::CompositorHandler},
};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd, time::Instant};

// Objects 1 to 5 belong to `client_surface`; Wayland needs new IDs to arrive in sequence.
const SURFACE: u32 = 4;
const MANAGER: u32 = 6;
const CONTENT: u32 = 7;
const SHM: u32 = 8;
const POOL: u32 = 9;
const BUFFER: u32 = 10;
const SECOND_BUFFER: u32 = 11;
const FRAME_CALLBACK: u32 = 12;
const COMMIT: [u32; 2] = [SURFACE, (8 << 16) | 6];

/// A surface with a session-name object and two 16×16 shm buffers, all on one wire.
fn named_client(
    display: &mut Display<State>,
    state: &mut State,
) -> anyhow::Result<(UnixStream, WlSurface)> {
    let (mut wire, surface, globals) = client_surface(display, state)?;
    bind_global(
        &mut wire,
        &globals,
        "floaters_switcher_content_manager_v1",
        2,
        MANAGER,
    )?;
    wire.write_all(&words(&[MANAGER, (16 << 16) | 1, CONTENT, SURFACE]))?;
    bind_global(&mut wire, &globals, "wl_shm", 1, SHM)?;
    let fd = fs::memfd_create(c"name-test", fs::MemfdFlags::CLOEXEC)?;
    fs::ftruncate(&fd, 2 * 16 * 16 * 4)?;
    let fds = [fd.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = net::SendAncillaryBuffer::new(&mut space);
    assert!(ancillary.push(net::SendAncillaryMessage::ScmRights(&fds)));
    let pool = words(&[SHM, 16 << 16, POOL, 2 * 16 * 16 * 4]);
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
        POOL,
        32 << 16,
        BUFFER,
        0,
        16,
        16,
        64,
        0,
        POOL,
        32 << 16,
        SECOND_BUFFER,
        16 * 16 * 4,
        16,
        16,
        64,
        0,
    ]))?;
    display.dispatch_clients(state)?;
    Ok((wire, surface))
}

fn name(wire: &mut UnixStream, chrome: u64, selected: u64) -> anyhow::Result<()> {
    let [chrome_hi, chrome_lo] = halves(chrome);
    let [selected_hi, selected_lo] = halves(selected);
    wire.write_all(&words(&[
        CONTENT,
        (24 << 16) | 1,
        chrome_hi,
        chrome_lo,
        selected_hi,
        selected_lo,
    ]))?;
    Ok(())
}

fn halves(value: u64) -> [u32; 2] {
    [
        u32::try_from(value >> 32).expect("shifted"),
        u32::try_from(value & u64::from(u32::MAX)).expect("masked"),
    ]
}

/// Attaches `buffer` to the surface and commits it.
fn commit_buffer(wire: &mut UnixStream, buffer: u32) -> anyhow::Result<()> {
    wire.write_all(&words(&[SURFACE, (20 << 16) | 1, buffer, 0, 0]))?;
    wire.write_all(&words(&COMMIT))?;
    Ok(())
}

fn shows(surface: &WlSurface) -> Option<(Option<u64>, Option<u64>)> {
    committed(surface).map(|content| (content.chrome, content.selected))
}

fn on_screen(chrome: u64, selected: u64) -> (Option<u64>, Option<u64>) {
    (Some(chrome), Some(selected))
}

#[test]
fn a_name_applies_with_the_commit_that_attaches_a_buffer() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = named_client(&mut display, &mut state)?;

    name(&mut wire, 1, 7)?;
    wire.write_all(&words(&COMMIT))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shows(&surface), None, "no buffer has been committed");

    commit_buffer(&mut wire, BUFFER)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shows(&surface), Some(on_screen(1, 7)));
    Ok(())
}

#[test]
fn a_commit_without_a_buffer_leaves_the_name_waiting_for_the_next_buffer() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = named_client(&mut display, &mut state)?;
    name(&mut wire, 1, 7)?;
    commit_buffer(&mut wire, BUFFER)?;
    display.dispatch_clients(&mut state)?;

    // A failed present leaves the name pending; a later commit may only ask for a frame callback.
    name(&mut wire, 2, 8)?;
    wire.write_all(&words(&[SURFACE, (12 << 16) | 3, FRAME_CALLBACK]))?;
    wire.write_all(&words(&COMMIT))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        shows(&surface),
        Some(on_screen(1, 7)),
        "the surface still holds the buffer named 1"
    );

    commit_buffer(&mut wire, SECOND_BUFFER)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shows(&surface), Some(on_screen(2, 8)));

    // Presenting the same frame again commits a buffer without a new name, and shows the same thing.
    commit_buffer(&mut wire, BUFFER)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shows(&surface), Some(on_screen(2, 8)));
    Ok(())
}

#[test]
fn a_name_stays_with_its_buffer_when_an_earlier_commit_waits_on_a_fence() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = named_client(&mut display, &mut state)?;
    name(&mut wire, 1, 7)?;
    commit_buffer(&mut wire, BUFFER)?;
    display.dispatch_clients(&mut state)?;

    let fence = compositor::Barrier::new(false);
    compositor::add_blocker(&surface, fence.clone());
    name(&mut wire, 2, 8)?;
    commit_buffer(&mut wire, SECOND_BUFFER)?;
    // The shell has rendered the next frame before the fenced buffer becomes current.
    name(&mut wire, 3, 9)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(
        shows(&surface),
        Some(on_screen(1, 7)),
        "a commit waiting on its fence has not replaced what is on screen"
    );

    fence.signal();
    let client = surface.client().expect("test client is connected");
    state
        .client_compositor_state(&client)
        .blocker_cleared(&mut state, &display.handle());
    assert_eq!(
        shows(&surface),
        Some(on_screen(2, 8)),
        "the fenced buffer keeps its own name, not the one sent after it"
    );

    commit_buffer(&mut wire, BUFFER)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(shows(&surface), Some(on_screen(3, 9)));
    Ok(())
}

#[test]
fn detaching_the_buffer_forgets_what_the_surface_showed() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = named_client(&mut display, &mut state)?;
    name(&mut wire, 1, 7)?;
    commit_buffer(&mut wire, BUFFER)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shows(&surface), Some(on_screen(1, 7)));

    wire.write_all(&words(&[SURFACE, (20 << 16) | 1, 0, 0, 0]))?;
    wire.write_all(&words(&COMMIT))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shows(&surface), None);
    Ok(())
}

#[test]
fn a_shrunken_card_belongs_to_the_name_it_amends() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = named_client(&mut display, &mut state)?;
    let shrunk = |surface: &WlSurface| committed(surface).and_then(|content| content.shrunk);
    let amend = |window: u64, scale: u32| {
        let [hi, lo] = halves(window);
        words(&[CONTENT, (20 << 16) | 3, hi, lo, scale])
    };

    name(&mut wire, 1, 7)?;
    wire.write_all(&amend(9, 63_000))?;
    commit_buffer(&mut wire, BUFFER)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        shrunk(&surface),
        Some(ShrunkCard {
            window: 9,
            scale: 63_000
        })
    );

    name(&mut wire, 1, 7)?;
    wire.write_all(&amend(9, 0))?;
    commit_buffer(&mut wire, SECOND_BUFFER)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shrunk(&surface).map(|card| card.scale), Some(1));

    name(&mut wire, 1, 7)?;
    commit_buffer(&mut wire, BUFFER)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shrunk(&surface), None, "a new name starts at full size");

    wire.write_all(&amend(9, 63_000))?;
    commit_buffer(&mut wire, SECOND_BUFFER)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shrunk(&surface), None, "there is no new name to amend");
    Ok(())
}

#[test]
fn a_card_springing_back_is_not_cut_short_by_a_forecast_at_rest() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, 2)?;
    key(&mut state, 56, true);
    tab(&mut state);
    let idle = session(&state);
    let forecast = buffer_of(&idle, Instant::now());
    let card = idle.cards[0].clone();
    state.pointer_location = point_in(card.geometry);
    state.switcher_button(0x110, ButtonState::Pressed);
    let pressed = session(&state);
    assert_ne!(pressed.chrome, idle.chrome);
    let springing = CommittedContent {
        shrunk: Some(ShrunkCard {
            window: card.window,
            scale: 64_000,
        }),
        ..buffer_of(&pressed, Instant::now())
    };
    let overlays = [Some(springing), Some(forecast)];
    assert_eq!(
        plan_overlays(&mut state, &overlays),
        Some((Decision::Shown, Some(0)))
    );
    state.pointer_location = (1.0, 1.0).into();
    state.switcher_motion();
    assert_eq!(session(&state).chrome, idle.chrome);
    assert_eq!(
        plan_overlays(&mut state, &overlays),
        Some((Decision::Held, Some(0)))
    );
    Ok(())
}

#[test]
fn a_cleared_name_describes_an_empty_overlay() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface) = named_client(&mut display, &mut state)?;
    name(&mut wire, 1, 7)?;
    commit_buffer(&mut wire, BUFFER)?;
    wire.write_all(&words(&[CONTENT, (8 << 16) | 2]))?;
    commit_buffer(&mut wire, SECOND_BUFFER)?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(shows(&surface), Some((None, None)));
    Ok(())
}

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

/// `count` windows, each with a distinct published ID and its client wire, on a 1280×800 output.
fn windows(
    display: &mut Display<State>,
    state: &mut State,
    count: usize,
) -> anyhow::Result<Vec<(WindowId, UnixStream)>> {
    let mut wires = Vec::new();
    for _ in 0..count {
        let (wire, _, id) = window_client(display, state, true)?;
        wires.push((id, wire));
    }
    for (external_id, window) in (100..).zip(state.windows.values_mut()) {
        window.external_id = external_id;
    }
    Ok(wires)
}

/// A 1280×800 output pages after 12 cards, so 13 windows give two pages.
const PAGED: usize = 13;

fn session(state: &State) -> floaters_ipc::Switcher {
    state
        .switcher
        .snapshot(&state.policy, &state.windows)
        .expect("session is open")
}

fn buffer_of(session: &floaters_ipc::Switcher, at: Instant) -> CommittedContent {
    CommittedContent {
        chrome: Some(session.chrome),
        selected: Some(session.selected),
        shrunk: None,
        at,
    }
}

fn plan(state: &mut State, content: Option<&CommittedContent>) -> Option<Decision> {
    plan_overlays(state, &[content.copied()]).map(|(decision, _)| decision)
}

/// Plans a frame over mapped overlays showing `overlays`, the way the output pass does.
fn plan_overlays(
    state: &mut State,
    overlays: &[Option<CommittedContent>],
) -> Option<(Decision, Option<usize>)> {
    state
        .switcher
        .plan_frame_for_test(overlays, &state.policy, &state.windows)
}

fn point_in(rect: [u32; 4]) -> Point<f64, Logical> {
    (
        f64::from(rect[0]) + f64::from(rect[2]) / 2.0,
        f64::from(rect[1]) + f64::from(rect[3]) / 2.0,
    )
        .into()
}

/// The compositor's window ID for a published card.
fn window_of(state: &State, external: u64) -> WindowId {
    *state
        .windows
        .iter()
        .find(|(_, window)| window.external_id == external)
        .expect("card window exists")
        .0
}

/// Tabs until the panel shows different cards; the page counter changes the chrome sooner.
fn next_page(state: &mut State, first_card: u64) -> floaters_ipc::Switcher {
    for _ in 0..PAGED {
        tab(state);
        let session = session(state);
        if session.cards[0].window != first_card {
            return session;
        }
    }
    panic!("Tab never reached another page");
}

#[test]
fn a_held_frame_draws_the_layout_its_buffer_names_and_hits_follow_it() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, PAGED)?;
    key(&mut state, 56, true);
    tab(&mut state);
    let first = session(&state);
    let first_buffer = buffer_of(&first, Instant::now());
    assert_eq!(plan(&mut state, Some(&first_buffer)), Some(Decision::Shown));

    let second = next_page(&mut state, first.cards[0].window);
    assert_eq!(
        plan(&mut state, Some(&first_buffer)),
        Some(Decision::Held),
        "the buffer still shows the first layout, which the session drew"
    );
    let shared_point = point_in(first.cards[0].geometry);
    let first_page_card = window_of(&state, first.cards[0].window);
    let second_page_card = window_of(&state, second.cards[0].window);
    assert_ne!(first_page_card, second_page_card);
    assert_eq!(
        state
            .switcher
            .visible_card_for_test(&state.policy, shared_point),
        Some(first_page_card),
        "a pointer lands on the card shown, not the one the session has moved to"
    );

    let second_buffer = buffer_of(&second, Instant::now());
    assert_eq!(
        plan(&mut state, Some(&second_buffer)),
        Some(Decision::Shown)
    );
    assert_eq!(
        state
            .switcher
            .visible_card_for_test(&state.policy, shared_point),
        Some(second_page_card)
    );
    key(&mut state, 56, false);
    Ok(())
}

#[test]
fn a_buffer_naming_an_unknown_layout_is_not_drawn_with_previews() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, 2)?;
    key(&mut state, 56, true);
    tab(&mut state);
    let session = session(&state);
    let unknown = CommittedContent {
        chrome: Some(session.chrome.wrapping_add(1)),
        selected: Some(session.selected),
        shrunk: None,
        at: Instant::now(),
    };
    assert_eq!(plan(&mut state, Some(&unknown)), Some(Decision::Bare));
    let unnamed = CommittedContent {
        chrome: None,
        selected: None,
        shrunk: None,
        at: Instant::now(),
    };
    assert_eq!(plan(&mut state, Some(&unnamed)), Some(Decision::Bare));
    assert_eq!(plan(&mut state, None), Some(Decision::Bare));
    assert_eq!(
        plan_overlays(&mut state, &[]),
        Some((Decision::Bare, None)),
        "an unmapped overlay is never drawn"
    );
    Ok(())
}

#[test]
fn a_reverse_opening_on_another_page_goes_without_the_stale_overlay() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, PAGED)?;
    let forecast = state
        .switcher
        .upcoming(
            &state.policy,
            &state.windows,
            false,
            state.shortcut_output(),
        )
        .expect("windows exist");
    let prerendered = buffer_of(&forecast, Instant::now());

    key(&mut state, 56, true);
    key(&mut state, 42, true);
    tab(&mut state);
    key(&mut state, 42, false);
    let opened = session(&state);
    assert_ne!(
        opened.chrome, forecast.chrome,
        "the last card is another page"
    );
    assert_eq!(
        plan(&mut state, Some(&prerendered)),
        Some(Decision::Bare),
        "a session that never drew the forecast cannot hold it"
    );
    assert_eq!(
        plan(&mut state, Some(&buffer_of(&opened, Instant::now()))),
        Some(Decision::Shown),
        "the overlay shows the session once the shell catches up"
    );
    key(&mut state, 56, false);
    Ok(())
}

#[test]
fn each_direction_forecast_is_the_session_it_opens() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, PAGED)?;
    assert_forecasts_open_their_sessions(&mut state);

    let ids: Vec<_> = state
        .policy
        .windows()
        .map(floaters_core::Window::id)
        .collect();
    for id in ids {
        state.policy.minimize(id)?;
    }
    assert_eq!(state.policy.focused(), None, "no window keeps the focus");
    assert_forecasts_open_their_sessions(&mut state);
    Ok(())
}

fn assert_forecasts_open_their_sessions(state: &mut State) {
    let forward = state
        .switcher
        .upcoming(
            &state.policy,
            &state.windows,
            false,
            state.shortcut_output(),
        )
        .expect("windows exist");
    let reverse = state
        .switcher
        .upcoming_reverse(
            &state.policy,
            &state.windows,
            false,
            state.shortcut_output(),
        )
        .expect("windows exist");
    let open_and_close = |state: &mut State, backwards: bool| {
        key(state, 56, true);
        if backwards {
            key(state, 42, true);
        }
        tab(state);
        if backwards {
            key(state, 42, false);
        }
        let opened = session(state);
        key(state, 1, true);
        key(state, 1, false);
        key(state, 56, false);
        opened
    };
    let same = |forecast: &floaters_ipc::Switcher, opened: &floaters_ipc::Switcher| {
        assert_eq!(
            (forecast.output, forecast.chrome, forecast.selected),
            (opened.output, opened.chrome, opened.selected)
        );
    };
    same(&forward, &open_and_close(state, false));
    same(&reverse, &open_and_close(state, true));
}

#[test]
fn a_reverse_first_frame_draws_the_surface_that_prepared_it() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, PAGED)?;
    let upcoming = |state: &State, reverse: bool| {
        if reverse {
            state.switcher.upcoming_reverse(
                &state.policy,
                &state.windows,
                false,
                state.shortcut_output(),
            )
        } else {
            state.switcher.upcoming(
                &state.policy,
                &state.windows,
                false,
                state.shortcut_output(),
            )
        }
        .expect("windows exist")
    };
    let forward = buffer_of(&upcoming(&state, false), Instant::now());
    let reverse = buffer_of(&upcoming(&state, true), Instant::now());
    assert_ne!(
        forward.chrome, reverse.chrome,
        "the last card is another page"
    );
    let overlays = [Some(forward), Some(reverse)];

    key(&mut state, 56, true);
    key(&mut state, 42, true);
    tab(&mut state);
    key(&mut state, 42, false);
    assert_eq!(
        plan_overlays(&mut state, &overlays),
        Some((Decision::Shown, Some(1))),
        "the reverse forecast is current on the first frame"
    );
    assert!(
        !state.switcher.chrome_waiting(),
        "the first frame needs no shell catch-up"
    );

    // Tabbing leaves the frozen forecast with an old selection; the primary catches up afterwards.
    tab(&mut state);
    let moved = session(&state);
    assert_eq!(
        plan_overlays(
            &mut state,
            &[Some(reverse), Some(buffer_of(&moved, Instant::now()))]
        ),
        Some((Decision::Shown, Some(1))),
        "the surface showing the selection wins"
    );
    key(&mut state, 1, true);
    key(&mut state, 1, false);
    key(&mut state, 56, false);
    Ok(())
}

#[test]
fn a_forward_first_frame_keeps_the_primary_surface_and_ignores_the_other() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, PAGED)?;
    let forward = buffer_of(
        &state
            .switcher
            .upcoming(
                &state.policy,
                &state.windows,
                false,
                state.shortcut_output(),
            )
            .expect("windows exist"),
        Instant::now(),
    );
    let reverse = buffer_of(
        &state
            .switcher
            .upcoming_reverse(
                &state.policy,
                &state.windows,
                false,
                state.shortcut_output(),
            )
            .expect("windows exist"),
        Instant::now(),
    );

    key(&mut state, 56, true);
    tab(&mut state);
    assert_eq!(
        plan_overlays(&mut state, &[Some(forward), Some(reverse)]),
        Some((Decision::Shown, Some(0)))
    );
    key(&mut state, 56, false);
    Ok(())
}

#[test]
fn among_surfaces_the_exact_state_beats_the_layout_and_the_newer_commit_breaks_ties()
-> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, 3)?;
    key(&mut state, 56, true);
    tab(&mut state);
    let first = session(&state);
    let older = buffer_of(&first, Instant::now());
    let newer = CommittedContent {
        at: Instant::now(),
        ..older
    };
    assert_eq!(
        plan_overlays(&mut state, &[Some(older), Some(newer)]),
        Some((Decision::Shown, Some(1))),
        "equally current surfaces resolve to the newer commit"
    );

    tab(&mut state);
    let moved = session(&state);
    assert_eq!(moved.chrome, first.chrome);
    assert_eq!(
        plan_overlays(
            &mut state,
            &[Some(older), Some(buffer_of(&moved, Instant::now()))]
        ),
        Some((Decision::Shown, Some(1))),
        "the surface already showing the selection wins over the trailing highlight"
    );
    assert_eq!(
        plan_overlays(&mut state, &[None, None]),
        Some((Decision::Bare, None)),
        "unnamed surfaces are not drawn"
    );
    Ok(())
}

#[test]
fn current_close_hover_beats_a_newer_forecast_with_the_same_selection() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, 3)?;
    key(&mut state, 56, true);
    tab(&mut state);
    let first = session(&state);
    let card = first
        .cards
        .iter()
        .find(|card| card.window == first.selected)
        .expect("the selected card is visible");
    state.pointer_location = point_in(card.close);
    state.switcher_motion();
    let hovered = session(&state);
    assert_eq!(hovered.selected, first.selected);
    assert_eq!(hovered.close_hover, Some(first.selected));
    let current = buffer_of(&hovered, Instant::now());
    let forecast = buffer_of(&first, current.at + Duration::from_millis(1));
    assert_eq!(
        plan_overlays(&mut state, &[Some(current), Some(forecast)]),
        Some((Decision::Shown, Some(0))),
        "a forecast repaint cannot hide the current close-button hover"
    );
    Ok(())
}

#[test]
fn a_selection_change_within_a_page_keeps_showing_the_overlay() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, 3)?;
    key(&mut state, 56, true);
    tab(&mut state);
    let first = session(&state);
    let buffer = buffer_of(&first, Instant::now());
    assert_eq!(plan(&mut state, Some(&buffer)), Some(Decision::Shown));

    tab(&mut state);
    let moved = session(&state);
    assert_ne!(moved.selected, first.selected);
    assert_eq!(moved.chrome, first.chrome);
    assert_eq!(
        plan(&mut state, Some(&buffer)),
        Some(Decision::Shown),
        "the highlight trails; the layout does not wait"
    );
    Ok(())
}

#[test]
fn a_changed_layout_re_aims_an_idle_pointer_without_moving_the_selection() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, PAGED)?;
    key(&mut state, 56, true);
    tab(&mut state);
    let first = session(&state);
    let first_buffer = buffer_of(&first, Instant::now());
    assert_eq!(plan(&mut state, Some(&first_buffer)), Some(Decision::Shown));
    let card = first.cards[0].clone();
    state.pointer_location = point_in(card.close);
    state.follow_switcher_chrome();
    assert_eq!(
        session(&state).close_hover,
        Some(card.window),
        "the first frame points the hover at what is under the pointer"
    );

    let second = next_page(&mut state, card.window);
    let second_buffer = buffer_of(&second, Instant::now());
    assert_eq!(
        plan(&mut state, Some(&second_buffer)),
        Some(Decision::Shown)
    );
    state.follow_switcher_chrome();
    let moved = session(&state);
    assert_eq!(moved.close_hover, Some(second.cards[0].window));
    assert_eq!(moved.selected, second.selected, "only real motion selects");
    key(&mut state, 56, false);
    Ok(())
}

#[test]
fn clicks_on_a_held_page_act_on_the_card_the_user_sees() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let mut wires = windows(&mut display, &mut state, PAGED)?;
    key(&mut state, 56, true);
    tab(&mut state);
    let first = session(&state);
    let first_buffer = buffer_of(&first, Instant::now());
    assert_eq!(plan(&mut state, Some(&first_buffer)), Some(Decision::Shown));
    let second = next_page(&mut state, first.cards[0].window);
    assert_eq!(plan(&mut state, Some(&first_buffer)), Some(Decision::Held));

    let card = first.cards[1].clone();
    state.pointer_location = (
        f64::from(card.close[0]) + 1.0,
        f64::from(card.close[1]) + 1.0,
    )
        .into();
    state.switcher_motion();
    state.switcher_button(0x110, ButtonState::Pressed);
    state.switcher_button(0x110, ButtonState::Released);
    display.flush_clients()?;
    let closed = window_of(&state, card.window);
    let wire = &mut wires
        .iter_mut()
        .find(|(id, _)| *id == closed)
        .expect("card window exists")
        .1;
    let close_event = words(&[10, (8 << 16) | 1]);
    assert!(
        drain(wire)?.windows(8).any(|event| event == close_event),
        "close reaches the window of the visible card"
    );
    assert!(
        !second
            .cards
            .iter()
            .any(|card| card.window == first.cards[1].window),
        "the second page cannot have received this click"
    );

    state.pointer_location = point_in(first.cards[0].geometry);
    state.switcher_motion();
    state.switcher_button(0x110, ButtonState::Pressed);
    state.switcher_button(0x110, ButtonState::Released);
    assert_eq!(
        state.policy.focused(),
        Some(window_of(&state, first.cards[0].window)),
        "activation follows the card shown under the pointer"
    );
    Ok(())
}

#[test]
fn a_trailing_highlight_stays_on_the_surface_drawn_last() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, 4)?;
    let forward = buffer_of(
        &state
            .switcher
            .upcoming(
                &state.policy,
                &state.windows,
                false,
                state.shortcut_output(),
            )
            .expect("windows exist"),
        Instant::now(),
    );
    // The shell happened to commit the reverse forecast after the forward one.
    let reverse = buffer_of(
        &state
            .switcher
            .upcoming_reverse(
                &state.policy,
                &state.windows,
                false,
                state.shortcut_output(),
            )
            .expect("windows exist"),
        forward.at + Duration::from_millis(1),
    );
    assert_eq!(forward.chrome, reverse.chrome, "one page holds every card");
    let overlays = [Some(forward), Some(reverse)];

    key(&mut state, 56, true);
    tab(&mut state);
    assert_eq!(
        plan_overlays(&mut state, &overlays),
        Some((Decision::Shown, Some(0)))
    );

    tab(&mut state);
    let moved = session(&state);
    assert_ne!(moved.selected, forward.selected.expect("named"));
    assert_ne!(moved.selected, reverse.selected.expect("named"));
    assert_eq!(
        plan_overlays(&mut state, &overlays),
        Some((Decision::Shown, Some(0))),
        "the highlight trails on the card just shown, not the reverse forecast's last card"
    );
    key(&mut state, 1, true);
    key(&mut state, 1, false);
    key(&mut state, 56, false);
    Ok(())
}

#[test]
fn leaving_a_close_button_keeps_the_highlight_while_the_shell_catches_up() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let _wires = windows(&mut display, &mut state, 4)?;
    let reverse = state
        .switcher
        .upcoming_reverse(
            &state.policy,
            &state.windows,
            false,
            state.shortcut_output(),
        )
        .expect("windows exist");
    let reverse = Some(buffer_of(&reverse, Instant::now()));
    key(&mut state, 56, true);
    tab(&mut state);
    let idle = session(&state);
    assert_ne!(
        Some(idle.selected),
        reverse.and_then(|buffer| buffer.selected)
    );
    let idle_buffer = Some(buffer_of(&idle, Instant::now()));
    assert_eq!(
        plan_overlays(&mut state, &[idle_buffer, reverse]),
        Some((Decision::Shown, Some(0)))
    );

    state.pointer_location = point_in(idle.cards[0].close);
    state.switcher_motion();
    let hovered = session(&state);
    assert_ne!(hovered.chrome, idle.chrome, "the close button lights up");
    let hovered_buffer = Some(buffer_of(&hovered, Instant::now()));
    assert_eq!(
        plan_overlays(&mut state, &[hovered_buffer, reverse]),
        Some((Decision::Shown, Some(0)))
    );

    state.pointer_location = (1.0, 1.0).into();
    state.switcher_motion();
    assert_eq!(session(&state).chrome, idle.chrome);
    assert_eq!(
        plan_overlays(&mut state, &[hovered_buffer, reverse]),
        Some((Decision::Held, Some(0))),
        "the reverse forecast has this layout but highlights another card"
    );

    // Tab moves the selection at once and leaves the hover under the pointer.
    state.pointer_location = point_in(idle.cards[0].close);
    state.switcher_motion();
    plan_overlays(&mut state, &[hovered_buffer, reverse]);
    tab(&mut state);
    let moved = session(&state).selected;
    assert_ne!(Some(moved), reverse.and_then(|buffer| buffer.selected));
    assert_eq!(
        plan_overlays(&mut state, &[hovered_buffer, reverse]),
        Some((Decision::Shown, Some(0)))
    );
    key(&mut state, 1, true);
    key(&mut state, 1, false);
    key(&mut state, 56, false);
    Ok(())
}
